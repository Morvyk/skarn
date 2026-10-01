//! libpam, by hand (01 §8.1): the handful of calls the lock screen makes, and the conversation
//! callback that hands PAM the password.
//!
//! `pam_start_confdir` is Linux-PAM ≥ 1.4 (exported as `pam_start_confdir@@LIBPAM_1.4`); it takes
//! the stack from a directory of the caller's choosing, which is how `[lock] pam_config_dir` and
//! the development tree's `data/pam/` work.
//!
//! **The answers PAM gets.** PAM frees each answer with `free`, so it must be a `malloc`ed copy of
//! the secret: it is made at the last moment from the secret's locked page, and the page itself is
//! zeroed when the [`Secret`] drops. Linux-PAM and its modules overwrite answers before freeing
//! them (`_pam_drop_reply`, `_pam_overwrite`); an answer this side still owns when a conversation
//! fails half-way is zeroed here before it is freed.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::ptr;

use skarn_panel_proto::Secret;
use zeroize::Zeroize;

pub const PAM_SUCCESS: c_int = 0;
pub const PAM_BUF_ERR: c_int = 5;
pub const PAM_PERM_DENIED: c_int = 6;
pub const PAM_AUTH_ERR: c_int = 7;
pub const PAM_CRED_INSUFFICIENT: c_int = 8;
pub const PAM_AUTHINFO_UNAVAIL: c_int = 9;
pub const PAM_USER_UNKNOWN: c_int = 10;
pub const PAM_MAXTRIES: c_int = 11;
pub const PAM_NEW_AUTHTOK_REQD: c_int = 12;
pub const PAM_CONV_ERR: c_int = 19;

pub const PAM_REFRESH_CRED: c_int = 0x0010;

pub const PAM_PROMPT_ECHO_OFF: c_int = 1;
pub const PAM_PROMPT_ECHO_ON: c_int = 2;
pub const PAM_ERROR_MSG: c_int = 3;
pub const PAM_TEXT_INFO: c_int = 4;

/// Linux-PAM's own bound on the messages of one conversation call.
const PAM_MAX_NUM_MSG: c_int = 32;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type ConvFn = unsafe extern "C" fn(c_int, *mut *const PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

#[repr(C)]
struct PamConv {
    conv: Option<ConvFn>,
    appdata_ptr: *mut c_void,
}

#[repr(C)]
struct PamHandle {
    _opaque: [u8; 0],
}

#[link(name = "pam")]
unsafe extern "C" {
    fn pam_start(service: *const c_char, user: *const c_char, conv: *const PamConv, pamh: *mut *mut PamHandle)
    -> c_int;
    fn pam_start_confdir(
        service: *const c_char,
        user: *const c_char,
        conv: *const PamConv,
        confdir: *const c_char,
        pamh: *mut *mut PamHandle,
    ) -> c_int;
    fn pam_authenticate(pamh: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_acct_mgmt(pamh: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_setcred(pamh: *mut PamHandle, flags: c_int) -> c_int;
    fn pam_end(pamh: *mut PamHandle, status: c_int) -> c_int;
    fn pam_strerror(pamh: *mut PamHandle, errnum: c_int) -> *const c_char;
}

/// The application's side of a PAM conversation.
pub trait Conversation {
    /// A prompt (`echo`: the answer may be shown). `None` fails the conversation
    /// (`PAM_CONV_ERR`): nobody answered.
    fn prompt(&mut self, echo: bool, text: &str) -> Option<Secret>;
    /// A message to show (`error`: `PAM_ERROR_MSG`, else `PAM_TEXT_INFO`).
    fn info(&mut self, error: bool, text: &str);
}

/// What the callback finds behind `appdata_ptr`.
struct ConvData<'c> {
    conversation: &'c mut dyn Conversation,
}

/// A PAM transaction, ended (`pam_end`) on drop with the last status.
pub struct Pam<'c> {
    handle: *mut PamHandle,
    last: c_int,
    /// Behind `conv.appdata_ptr`; boxed so that its address stays put.
    _data: Box<ConvData<'c>>,
    /// PAM keeps a copy of the `pam_conv` struct, not a pointer to it, but the box is kept anyway.
    _conv: Box<PamConv>,
    _borrow: PhantomData<&'c mut dyn Conversation>,
}

impl<'c> Pam<'c> {
    /// `pam_start` (`confdir` `None`: the system's directories) or `pam_start_confdir`.
    pub fn start(
        service: &str,
        user: &CStr,
        confdir: Option<&Path>,
        conversation: &'c mut dyn Conversation,
    ) -> Result<Pam<'c>, String> {
        let service = CString::new(service).map_err(|_| "the service name has a NUL".to_string())?;
        let confdir = confdir
            .map(|dir| {
                CString::new(dir.as_os_str().as_encoded_bytes()).map_err(|_| "the PAM directory has a NUL".to_string())
            })
            .transpose()?;
        let mut data = Box::new(ConvData { conversation });
        let conv = Box::new(PamConv {
            conv: Some(converse),
            appdata_ptr: (&mut *data as *mut ConvData<'c>).cast(),
        });
        let mut handle = ptr::null_mut();
        // Every pointer is valid for the call; `data` outlives the handle (dropped after
        // `pam_end` in `Drop`).
        let status = unsafe {
            match &confdir {
                Some(dir) => pam_start_confdir(service.as_ptr(), user.as_ptr(), &*conv, dir.as_ptr(), &mut handle),
                None => pam_start(service.as_ptr(), user.as_ptr(), &*conv, &mut handle),
            }
        };
        // A failed start frees its handle itself (Linux-PAM sets it to NULL): ending it here
        // would free it twice.
        if status != PAM_SUCCESS || handle.is_null() {
            return Err(strerror(ptr::null_mut(), status));
        }
        Ok(Pam {
            handle,
            last: PAM_SUCCESS,
            _data: data,
            _conv: conv,
            _borrow: PhantomData,
        })
    }

    pub fn authenticate(&mut self) -> c_int {
        // The handle is live until `Drop`.
        self.last = unsafe { pam_authenticate(self.handle, 0) };
        self.last
    }

    pub fn acct_mgmt(&mut self) -> c_int {
        self.last = unsafe { pam_acct_mgmt(self.handle, 0) };
        self.last
    }

    pub fn refresh_cred(&mut self) -> c_int {
        // Not recorded as the last status: a stack without credentials (a test's) fails here
        // and that changes nothing about the unlock.
        unsafe { pam_setcred(self.handle, PAM_REFRESH_CRED) }
    }

    /// PAM's text for `status`.
    pub fn strerror(&self, status: c_int) -> String {
        strerror(self.handle, status)
    }
}

impl Drop for Pam<'_> {
    fn drop(&mut self) {
        // Started by `start`, ended once.
        unsafe { pam_end(self.handle, self.last) };
    }
}

fn strerror(handle: *mut PamHandle, status: c_int) -> String {
    // pam_strerror accepts any handle, NULL included, and returns a static string.
    let text = unsafe { pam_strerror(handle, status) };
    if text.is_null() {
        return format!("PAM error {status}");
    }
    unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
}

/// The conversation callback: never unwinds into C.
unsafe extern "C" fn converse(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    // SAFETY: PAM passes the pointers of its conversation contract; `appdata` is the
    // `ConvData` of the handle that calls.
    catch_unwind(AssertUnwindSafe(|| unsafe {
        converse_inner(num_msg, msg, resp, appdata)
    }))
    .unwrap_or(PAM_CONV_ERR)
}

unsafe fn converse_inner(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata: *mut c_void,
) -> c_int {
    if !(1..=PAM_MAX_NUM_MSG).contains(&num_msg) || msg.is_null() || resp.is_null() || appdata.is_null() {
        return PAM_CONV_ERR;
    }
    let data = unsafe { &mut *appdata.cast::<ConvData<'_>>() };
    let count = num_msg as usize;
    let replies = unsafe { libc::calloc(count, size_of::<PamResponse>()) }.cast::<PamResponse>();
    if replies.is_null() {
        return PAM_BUF_ERR;
    }
    for i in 0..count {
        // Linux-PAM's layout: `msg` is an array of `num_msg` pointers.
        let message = unsafe { *msg.add(i) };
        if message.is_null() {
            unsafe { free_replies(replies, count) };
            return PAM_CONV_ERR;
        }
        let (style, text) = unsafe {
            let text = (*message).msg;
            let text = if text.is_null() {
                String::new()
            } else {
                CStr::from_ptr(text).to_string_lossy().into_owned()
            };
            ((*message).msg_style, text)
        };
        match style {
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                let Some(answer) = data.conversation.prompt(style == PAM_PROMPT_ECHO_ON, &text) else {
                    unsafe { free_replies(replies, count) };
                    return PAM_CONV_ERR;
                };
                let copy = malloc_copy(answer.expose());
                drop(answer);
                if copy.is_null() {
                    unsafe { free_replies(replies, count) };
                    return PAM_BUF_ERR;
                }
                unsafe { (*replies.add(i)).resp = copy };
            }
            PAM_ERROR_MSG | PAM_TEXT_INFO => data.conversation.info(style == PAM_ERROR_MSG, &text),
            _ => {
                unsafe { free_replies(replies, count) };
                return PAM_CONV_ERR;
            }
        }
    }
    unsafe { *resp = replies };
    PAM_SUCCESS
}

/// A NUL-terminated `malloc`ed copy of `bytes`, for PAM to own and free; null when out of memory.
fn malloc_copy(bytes: &[u8]) -> *mut c_char {
    // One byte more for the NUL; the copy stays within the allocation.
    let copy = unsafe { libc::malloc(bytes.len() + 1) }.cast::<u8>();
    if !copy.is_null() {
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), copy, bytes.len());
            *copy.add(bytes.len()) = 0;
        }
    }
    copy.cast()
}

/// Zeroes and frees the answers made so far, and the array: the conversation failed, so PAM
/// never sees them.
unsafe fn free_replies(replies: *mut PamResponse, count: usize) {
    for i in 0..count {
        let answer = unsafe { (*replies.add(i)).resp };
        if !answer.is_null() {
            unsafe {
                let len = libc::strlen(answer);
                std::slice::from_raw_parts_mut(answer.cast::<u8>(), len).zeroize();
                libc::free(answer.cast());
            }
        }
    }
    unsafe { libc::free(replies.cast()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers prompts from a list and records what it was shown.
    struct Script {
        answers: Vec<Option<&'static [u8]>>,
        prompts: Vec<(bool, String)>,
        infos: Vec<(bool, String)>,
    }

    impl Conversation for Script {
        fn prompt(&mut self, echo: bool, text: &str) -> Option<Secret> {
            self.prompts.push((echo, text.into()));
            self.answers.remove(0).map(|bytes| Secret::from_bytes(bytes).unwrap())
        }

        fn info(&mut self, error: bool, text: &str) {
            self.infos.push((error, text.into()));
        }
    }

    /// Calls the callback as PAM does, and returns its status and answers (freed here).
    fn call(script: &mut Script, messages: &[(c_int, &str)]) -> (c_int, Vec<Option<Vec<u8>>>) {
        let texts: Vec<CString> = messages.iter().map(|(_, text)| CString::new(*text).unwrap()).collect();
        let structs: Vec<PamMessage> = messages
            .iter()
            .zip(&texts)
            .map(|((style, _), text)| PamMessage {
                msg_style: *style,
                msg: text.as_ptr(),
            })
            .collect();
        let mut pointers: Vec<*const PamMessage> = structs.iter().map(|m| m as *const PamMessage).collect();
        let mut data = ConvData { conversation: script };
        let mut replies: *mut PamResponse = ptr::null_mut();
        let status = unsafe {
            converse(
                pointers.len() as c_int,
                pointers.as_mut_ptr(),
                &mut replies,
                (&mut data as *mut ConvData<'_>).cast(),
            )
        };
        let mut answers = Vec::new();
        if status == PAM_SUCCESS {
            for i in 0..messages.len() {
                let answer = unsafe { (*replies.add(i)).resp };
                answers.push((!answer.is_null()).then(|| unsafe { CStr::from_ptr(answer) }.to_bytes().to_vec()));
            }
            unsafe { free_replies(replies, messages.len()) };
        } else {
            assert!(replies.is_null(), "a failed conversation hands PAM no answers");
        }
        (status, answers)
    }

    fn script(answers: Vec<Option<&'static [u8]>>) -> Script {
        Script {
            answers,
            prompts: Vec::new(),
            infos: Vec::new(),
        }
    }

    #[test]
    fn prompts_are_answered_and_messages_shown() {
        let mut s = script(vec![Some(b"secret"), Some(b"123")]);
        let (status, answers) = call(
            &mut s,
            &[
                (PAM_TEXT_INFO, "hello"),
                (PAM_PROMPT_ECHO_OFF, "Password: "),
                (PAM_ERROR_MSG, "careful"),
                (PAM_PROMPT_ECHO_ON, "Code: "),
            ],
        );
        assert_eq!(status, PAM_SUCCESS);
        assert_eq!(
            answers,
            vec![None, Some(b"secret".to_vec()), None, Some(b"123".to_vec())]
        );
        assert_eq!(s.prompts, vec![(false, "Password: ".into()), (true, "Code: ".into())]);
        assert_eq!(s.infos, vec![(false, "hello".into()), (true, "careful".into())]);
    }

    #[test]
    fn an_unanswered_prompt_or_an_unknown_style_fails_the_conversation() {
        let mut s = script(vec![Some(b"a"), None]);
        let (status, _) = call(&mut s, &[(PAM_PROMPT_ECHO_OFF, "1"), (PAM_PROMPT_ECHO_OFF, "2")]);
        assert_eq!(status, PAM_CONV_ERR);
        let mut s = script(vec![]);
        assert_eq!(call(&mut s, &[(99, "?")]).0, PAM_CONV_ERR);
        let mut data = ConvData { conversation: &mut s };
        let mut replies = ptr::null_mut();
        let appdata = (&mut data as *mut ConvData<'_>).cast();
        assert_eq!(
            unsafe { converse(0, ptr::null_mut(), &mut replies, appdata) },
            PAM_CONV_ERR
        );
    }

    /// The answer's page is zero once the answer is handed over: only PAM's `malloc`ed copy is
    /// left, and PAM owns it.
    #[test]
    fn the_answers_page_is_zeroed_after_the_copy() {
        struct Watch(Option<*const u8>);
        impl Conversation for Watch {
            fn prompt(&mut self, _: bool, _: &str) -> Option<Secret> {
                let secret = Secret::from_bytes(&[0x5a; 64]).unwrap();
                self.0 = Some(secret.page().as_ptr());
                Some(secret)
            }
            fn info(&mut self, _: bool, _: &str) {}
        }
        let mut watch = Watch(None);
        let text = CString::new("Password: ").unwrap();
        let message = PamMessage {
            msg_style: PAM_PROMPT_ECHO_OFF,
            msg: text.as_ptr(),
        };
        let mut pointers = [&message as *const PamMessage];
        let mut data = ConvData {
            conversation: &mut watch,
        };
        let mut replies: *mut PamResponse = ptr::null_mut();
        let status = unsafe {
            converse(
                1,
                pointers.as_mut_ptr(),
                &mut replies,
                (&mut data as *mut ConvData<'_>).cast(),
            )
        };
        assert_eq!(status, PAM_SUCCESS);
        let page = watch.0.unwrap();
        // The dropped page stays mapped in this thread's pool (SecretPage), zeroed.
        assert!(unsafe { std::slice::from_raw_parts(page, 64) }.iter().all(|&b| b == 0));
        let copy = unsafe { CStr::from_ptr((*replies).resp) }.to_bytes();
        assert_eq!(copy, &[0x5a; 64][..]);
        unsafe { free_replies(replies, 1) };
    }
}
