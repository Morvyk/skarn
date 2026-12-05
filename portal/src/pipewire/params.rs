//! The params a stream negotiates with: what it offers, what it needs once a format is fixed,
//! and how to read the format a consumer chose.
//!
//! A stream connects with one `EnumFormat` per layout it can deliver, the preferred first: raw
//! video of exactly the capture's buffer size, a variable frame rate (`framerate` 0/1) and a
//! `maxFramerate` from 1 up to the source's refresh. The layouts it can deliver as dma-bufs come
//! first, each with the modifiers it can be allocated with (`VIDEO_modifier`, `MANDATORY`, so
//! that a consumer that knows no modifiers never takes them, and `DONT_FIXATE`, so that PipeWire
//! leaves the choice among them to the stream), then the layouts it delivers as memfds, without
//! a modifier. The consumer picks one and PipeWire hands it back as the `Format` ([`Chosen`]):
//!
//! * with modifiers still to choose from (those both sides take), the stream allocates a buffer
//!   with them and offers that layout again with the one modifier the allocation got, alone and
//!   before everything else ([`fixated_format`]); the consumer then chooses that;
//! * with a fixed modifier, the stream asks for dma-bufs (`Buffers` of one block per plane);
//! * without a modifier, for memfds of `width × 4`-byte rows.
//!
//! The portal allocates the buffers itself either way, and asks for the metadata it fills in
//! every buffer (`Meta`: the header with the timestamp, the damage, the transform, and in the
//! Metadata cursor mode the pointer, with room for an image of [`CURSOR_BITMAP_SIZE`] pixels a
//! side, as KWin asks for it; OBS and libwebrtc take anything up to 1024).
//!
//! Pods are built as [`Object`]s and serialised to bytes, which must outlive the call that
//! hands them to PipeWire ([`pods`]).

use std::io::Cursor;
use std::mem::size_of;
use std::rc::Rc;

use ::pipewire::spa;
use spa::param::video::VideoInfoRaw;
use spa::pod::deserialize::PodDeserializer;
use spa::pod::serialize::PodSerializer;
use spa::pod::{ChoiceValue, Object, Pod, PodPropFlags, Property, PropertyFlags, Value};
use spa::sys;
use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};

use super::formats::{self, PixelFormat};
use super::meta::cursor_meta_size;
use crate::capture::constraints::MOD_INVALID;
use crate::capture::dmabuf::Device;
use crate::capture::shm::BYTES_PER_PIXEL;

/// How many buffers a stream asks for, at least and at most: one in Skarn's hands (a capture
/// waits there until the source changes) and two on their way back, for a buffer comes back to
/// the stream two buffers after it went (see `stream.rs`). A consumer that keeps buffers
/// longer needs more: a cast that has none left asks for one more ([`buffer_count`]).
pub const BUFFERS: (i32, i32, i32) = (3, 2, 8);

/// How many buffers a stream of the Metadata cursor mode asks for: one more, which carries the
/// pointer alone while the source is idle and Skarn holds its one; never fewer than three.
pub const POINTER_BUFFERS: (i32, i32, i32) = (4, 3, 8);

/// How many buffers a stream asks for (with `cursor`, one of the Metadata cursor mode) that
/// ran out of them `extra` times: that many more, up to the most it takes.
pub fn buffer_count(cursor: bool, extra: i32) -> (i32, i32, i32) {
    let (default, min, max) = if cursor { POINTER_BUFFERS } else { BUFFERS };
    (default.saturating_add(extra.max(0)).min(max), min, max)
}

/// The most damage rectangles a buffer carries; more are merged into the last one.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// The side of the largest pointer image the cursor metadata holds unscaled: a 64-pixel cursor
/// at scale 4. Larger ones are scaled down to fit.
pub const CURSOR_BITMAP_SIZE: u32 = 256;

/// The layouts a stream offers as dma-bufs, and the device they are allocated on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmabufOffer {
    pub device: Rc<Device>,
    /// Each layout with the modifiers it can be allocated with, the preferred layout first.
    pub formats: Vec<(&'static PixelFormat, Vec<u64>)>,
}

impl DmabufOffer {
    /// The modifiers offered for `format`; none if it is not offered as dma-bufs.
    pub fn modifiers(&self, format: &PixelFormat) -> &[u64] {
        self.formats
            .iter()
            .find(|(offered, _)| *offered == format)
            .map_or(&[], |(_, modifiers)| modifiers)
    }
}

/// What a stream offers: the layouts as dma-bufs, then as memfds, the preferred first, of one
/// size, at up to a rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// `None`: memfds only.
    pub dmabuf: Option<DmabufOffer>,
    pub shm: Vec<&'static PixelFormat>,
    /// Width and height in pixels: the capture's buffer size.
    pub size: (u32, u32),
    /// The highest `maxFramerate` a consumer may choose, and the default.
    pub max_fps: u32,
}

impl Offer {
    /// One `EnumFormat` per layout, the dma-buf ones first, serialised.
    pub fn enum_formats(&self) -> Vec<Vec<u8>> {
        let dmabuf = self.dmabuf.iter().flat_map(|dmabuf| &dmabuf.formats);
        let dmabuf =
            dmabuf.filter_map(|(format, modifiers)| dmabuf_enum_format(format, self.size, self.max_fps, modifiers));
        let shm = self
            .shm
            .iter()
            .map(|format| enum_format(format, self.size, self.max_fps));
        dmabuf.chain(shm).map(|object| serialize(&object)).collect()
    }

    /// The same offer without dma-bufs.
    pub fn shm_only(&self) -> Offer {
        Offer {
            dmabuf: None,
            ..self.clone()
        }
    }
}

/// What a consumer chose, fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Negotiated {
    pub format: &'static PixelFormat,
    /// Width and height in pixels.
    pub size: (u32, u32),
    /// The `maxFramerate` it fixed, rounded up to whole frames a second; `None` if it fixed none.
    pub max_fps: Option<u32>,
    /// The modifier of dma-bufs; `None` for memfds.
    pub modifier: Option<u64>,
}

impl Negotiated {
    /// Bytes per row of a memfd.
    pub fn stride(&self) -> u32 {
        self.size.0 * BYTES_PER_PIXEL
    }

    /// Bytes of a whole memfd.
    pub fn data_len(&self) -> u32 {
        self.stride() * self.size.1
    }
}

/// A `Format` a consumer chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// Everything is fixed: the buffers follow.
    Fixed(Negotiated),
    /// A dma-buf layout whose modifier is the stream's to choose (`DONT_FIXATE`) among these,
    /// which the consumer takes too, its preferred first. The format's `modifier` is `None`.
    Modifiers(Negotiated, Vec<u64>),
}

fn property(key: u32, value: Value) -> Property {
    Property::new(key, value)
}

fn id(value: u32) -> Value {
    Value::Id(Id(value))
}

/// The `EnumFormat` of `format` in memfds of `size`, at up to `max_fps` frames a second.
pub fn enum_format(format: &PixelFormat, (width, height): (u32, u32), max_fps: u32) -> Object {
    let max_fps = max_fps.max(1);
    Object {
        type_: sys::SPA_TYPE_OBJECT_Format,
        id: sys::SPA_PARAM_EnumFormat,
        properties: vec![
            property(sys::SPA_FORMAT_mediaType, id(sys::SPA_MEDIA_TYPE_video)),
            property(sys::SPA_FORMAT_mediaSubtype, id(sys::SPA_MEDIA_SUBTYPE_raw)),
            property(sys::SPA_FORMAT_VIDEO_format, id(format.video.as_raw())),
            property(
                sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle { width, height }),
            ),
            // Frames come when the source changes: a variable rate.
            property(
                sys::SPA_FORMAT_VIDEO_framerate,
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_maxFramerate,
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: max_fps, denom: 1 },
                        min: Fraction { num: 1, denom: 1 },
                        max: Fraction { num: max_fps, denom: 1 },
                    },
                ))),
            ),
        ],
    }
}

/// `object` with the modifier property `value`, flagged `flags`, after its format.
fn with_modifier(mut object: Object, flags: PropertyFlags, value: Value) -> Object {
    let at = object
        .properties
        .iter()
        .position(|property| property.key == sys::SPA_FORMAT_VIDEO_format)
        .map_or(object.properties.len(), |index| index + 1);
    object.properties.insert(
        at,
        Property {
            key: sys::SPA_FORMAT_VIDEO_modifier,
            flags,
            value,
        },
    );
    object
}

/// The `EnumFormat` of `format` as dma-bufs with one of `modifiers`, the first preferred, among
/// which the stream chooses (`MANDATORY | DONT_FIXATE`); `None` without a modifier to offer.
/// INVALID is never offered.
pub fn dmabuf_enum_format(format: &PixelFormat, size: (u32, u32), max_fps: u32, modifiers: &[u64]) -> Option<Object> {
    let modifiers: Vec<i64> = modifiers
        .iter()
        .filter(|modifier| **modifier != MOD_INVALID)
        .map(|modifier| *modifier as i64)
        .collect();
    let default = *modifiers.first()?;
    // Every modifier among the alternatives, the default too: that is how PipeWire's own
    // producers and consumers list them, and how an intersection keeps them all.
    let choice = Value::Choice(ChoiceValue::Long(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Enum {
            default,
            alternatives: modifiers,
        },
    )));
    Some(with_modifier(
        enum_format(format, size, max_fps),
        PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
        choice,
    ))
}

/// The `EnumFormat` of `format` as dma-bufs with `modifier` alone (`MANDATORY` only): what the
/// stream offers first once it chose the modifier.
pub fn fixated_format(format: &PixelFormat, size: (u32, u32), max_fps: u32, modifier: u64) -> Object {
    with_modifier(
        enum_format(format, size, max_fps),
        PropertyFlags::MANDATORY,
        Value::Long(modifier as i64),
    )
}

fn int(value: u32) -> Value {
    Value::Int(i32::try_from(value).unwrap_or(i32::MAX))
}

/// A `Buffers` param: `count` buffers (the default, the fewest and the most) of `blocks` datas
/// of `data_type` each, with `sizes` (size and stride) when the stream decides them.
fn buffers(count: (i32, i32, i32), blocks: u32, data_type: u32, sizes: Vec<Property>) -> Object {
    let (default, min, max) = count;
    let mut properties = vec![
        property(
            sys::SPA_PARAM_BUFFERS_buffers,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range { default, min, max },
            ))),
        ),
        property(sys::SPA_PARAM_BUFFERS_blocks, int(blocks)),
    ];
    properties.extend(sizes);
    properties.push(property(sys::SPA_PARAM_BUFFERS_align, Value::Int(16)));
    properties.push(property(
        sys::SPA_PARAM_BUFFERS_dataType,
        Value::Choice(ChoiceValue::Int(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Flags {
                default: 1 << data_type,
                flags: Vec::new(),
            },
        ))),
    ));
    Object {
        type_: sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: sys::SPA_PARAM_Buffers,
        properties,
    }
}

/// The `Buffers` param for `count` memfds ([`BUFFERS`] or [`POINTER_BUFFERS`]) holding
/// `negotiated`'s frames: one block of `width × 4`-byte rows each.
pub fn shm_buffers(negotiated: &Negotiated, count: (i32, i32, i32)) -> Object {
    buffers(
        count,
        1,
        sys::SPA_DATA_MemFd,
        vec![
            property(sys::SPA_PARAM_BUFFERS_size, int(negotiated.data_len())),
            property(sys::SPA_PARAM_BUFFERS_stride, int(negotiated.stride())),
        ],
    )
}

/// The `Buffers` param for `count` dma-bufs of `planes` planes: one block each, whose size and
/// stride the allocator decides.
pub fn dmabuf_buffers(planes: u32, count: (i32, i32, i32)) -> Object {
    buffers(count, planes.max(1), sys::SPA_DATA_DmaBuf, Vec::new())
}

/// A `Meta` param for metadata of `type_`, `size` bytes (or a range of sizes).
fn meta(type_: u32, size: Value) -> Object {
    Object {
        type_: sys::SPA_TYPE_OBJECT_ParamMeta,
        id: sys::SPA_PARAM_Meta,
        properties: vec![
            property(sys::SPA_PARAM_META_type, id(type_)),
            property(sys::SPA_PARAM_META_size, size),
        ],
    }
}

fn int_size<T>(count: usize) -> i32 {
    (size_of::<T>() * count) as i32
}

/// The metadata every buffer carries: the header (timestamp and sequence number), up to
/// [`MAX_DAMAGE_RECTS`] damage rectangles (at least one), and the transform; with `cursor` (the
/// Metadata cursor mode) the pointer too, with room for an image of [`CURSOR_BITMAP_SIZE`]
/// pixels a side. That size is fixed rather than a range: PipeWire would settle a range on the
/// consumer's default, 64 pixels a side for OBS and libwebrtc, too small for a pointer at a
/// large scale.
pub fn metas(cursor: bool) -> Vec<Object> {
    let region = int_size::<sys::spa_meta_region>;
    let mut metas = vec![
        meta(sys::SPA_META_Header, Value::Int(int_size::<sys::spa_meta_header>(1))),
        meta(
            sys::SPA_META_VideoDamage,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: region(MAX_DAMAGE_RECTS),
                    min: region(1),
                    max: region(MAX_DAMAGE_RECTS),
                },
            ))),
        ),
        meta(
            sys::SPA_META_VideoTransform,
            Value::Int(int_size::<sys::spa_meta_videotransform>(1)),
        ),
    ];
    if cursor {
        let size = cursor_meta_size(CURSOR_BITMAP_SIZE, CURSOR_BITMAP_SIZE) as i32;
        metas.push(meta(sys::SPA_META_Cursor, Value::Int(size)));
    }
    metas
}

/// The params a stream sets once `negotiated` is fixed: its buffers (dma-bufs of `planes`
/// planes when it has a modifier, else memfds; `extra` more than it first asked for, see
/// [`buffer_count`]), then its metadata; with `cursor` (the Metadata cursor mode) three buffers
/// at least, and the pointer's metadata.
pub fn after_format(negotiated: &Negotiated, planes: u32, cursor: bool, extra: i32) -> Vec<Vec<u8>> {
    let count = buffer_count(cursor, extra);
    let buffers = match negotiated.modifier {
        Some(_) => dmabuf_buffers(planes, count),
        None => shm_buffers(negotiated, count),
    };
    let mut params = vec![serialize(&buffers)];
    params.extend(metas(cursor).iter().map(serialize));
    params
}

/// The modifiers a `VIDEO_modifier` value names, in order and each once: a single one, or a
/// list to choose from.
fn modifiers(value: Value) -> Result<Vec<u64>, String> {
    let listed = match value {
        Value::Long(modifier) => vec![modifier],
        Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::None(modifier)))) => vec![modifier],
        Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::Enum { default, alternatives }))) => {
            std::iter::once(default).chain(alternatives).collect()
        }
        other => return Err(format!("the modifier is {other:?}, not one or a list of 64-bit values")),
    };
    let mut modifiers: Vec<u64> = Vec::new();
    for modifier in listed.into_iter().map(|modifier| modifier as u64) {
        if !modifiers.contains(&modifier) {
            modifiers.push(modifier);
        }
    }
    Ok(modifiers)
}

/// Reads the `Format` a consumer chose. Fails for a layout the portal did not offer (a 10-bit
/// one without a modifier: those never go through shm), an empty size, or a modifier that is no
/// 64-bit value, INVALID, or several left to choose from by nobody.
pub fn parse_format(pod: &Pod) -> Result<Chosen, String> {
    let mut info = VideoInfoRaw::new();
    info.parse(pod)
        .map_err(|err| format!("the format is not raw video: {err}"))?;
    let modifier = pod
        .as_object()
        .ok()
        .and_then(|object| object.find_prop(Id(sys::SPA_FORMAT_VIDEO_modifier)));
    let format = formats::by_video(info.format())
        .filter(|format| modifier.is_some() || format.shm_capable())
        .ok_or_else(|| format!("the format is {:?}, which the portal does not offer", info.format()))?;
    let size = info.size();
    if size.width == 0 || size.height == 0 {
        return Err(format!("the format has the size {}x{}", size.width, size.height));
    }
    let rate = info.max_framerate();
    let max_fps = (rate.num > 0 && rate.denom > 0).then(|| rate.num.div_ceil(rate.denom));
    let negotiated = Negotiated {
        format,
        size: (size.width, size.height),
        max_fps,
        modifier: None,
    };
    let Some(modifier) = modifier else {
        return Ok(Chosen::Fixed(negotiated));
    };
    // The deserialiser wants the value padded to 8 bytes, as it is inside the object.
    let mut bytes = modifier.value().as_bytes().to_vec();
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    let (_, value) =
        PodDeserializer::deserialize_any_from(&bytes).map_err(|err| format!("the modifier cannot be read: {err:?}"))?;
    let mut candidates = modifiers(value)?;
    candidates.retain(|modifier| *modifier != MOD_INVALID);
    if modifier.flags().contains(PodPropFlags::DONT_FIXATE) {
        if candidates.is_empty() {
            return Err("the format has no modifier but INVALID to choose from".into());
        }
        return Ok(Chosen::Modifiers(negotiated, candidates));
    }
    match candidates[..] {
        [modifier] => Ok(Chosen::Fixed(Negotiated {
            modifier: Some(modifier),
            ..negotiated
        })),
        [] => Err("the format's modifier is INVALID".into()),
        _ => Err(format!(
            "the format leaves {} modifiers to choose from",
            candidates.len()
        )),
    }
}

/// `object` as the bytes of a pod.
pub fn serialize(object: &Object) -> Vec<u8> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object.clone()))
        .expect("pods of plain values serialise")
        .0
        .into_inner()
}

/// Serialised params as the pods PipeWire takes.
pub fn pods(params: &[Vec<u8>]) -> Vec<&Pod> {
    params
        .iter()
        .map(|bytes| Pod::from_bytes(bytes).expect("serialised pods parse"))
        .collect()
}

#[cfg(test)]
mod tests {
    use spa::param::video::VideoFormat;

    use super::*;
    use crate::capture::dmabuf::testing::{BLOCK_LINEAR, nvidia};
    use crate::pipewire::formats::FORMATS;

    /// Parses `bytes` back into a value.
    fn parse(bytes: &[u8]) -> Object {
        match PodDeserializer::deserialize_any_from(bytes).expect("a pod").1 {
            Value::Object(object) => object,
            other => panic!("not an object: {other:?}"),
        }
    }

    /// The value of property `key` of the serialised object `bytes`, found as PipeWire finds it,
    /// with its flags.
    fn find(bytes: &[u8], key: u32) -> Option<(PodPropFlags, Value)> {
        let pod = Pod::from_bytes(bytes).expect("a pod");
        let flags = pod.as_object().expect("an object").find_prop(Id(key))?.flags();
        let property = parse(bytes)
            .properties
            .into_iter()
            .find(|property| property.key == key)?;
        Some((flags, property.value))
    }

    fn bgrx() -> &'static PixelFormat {
        formats::by_video(VideoFormat::BGRx).unwrap()
    }

    fn bgra() -> &'static PixelFormat {
        formats::by_video(VideoFormat::BGRA).unwrap()
    }

    /// The format `pod` fixes, which must be fixed.
    fn fixed(pod: &[u8]) -> Result<Negotiated, String> {
        match parse_format(Pod::from_bytes(pod).unwrap())? {
            Chosen::Fixed(negotiated) => Ok(negotiated),
            chosen => panic!("not fixed: {chosen:?}"),
        }
    }

    #[test]
    fn enum_formats_offer_one_layout_each_at_the_capture_size() {
        let offer = Offer {
            dmabuf: None,
            shm: vec![bgrx(), formats::by_video(VideoFormat::RGBA).unwrap()],
            size: (1920, 1080),
            max_fps: 144,
        };
        let pods = offer.enum_formats();
        assert_eq!(pods.len(), 2);
        let object = parse(&pods[0]);
        assert_eq!(
            (object.type_, object.id),
            (sys::SPA_TYPE_OBJECT_Format, sys::SPA_PARAM_EnumFormat)
        );
        assert_eq!(
            object,
            enum_format(bgrx(), (1920, 1080), 144),
            "survives the round trip"
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_mediaType),
            Some((PodPropFlags::empty(), id(sys::SPA_MEDIA_TYPE_video)))
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_mediaSubtype),
            Some((PodPropFlags::empty(), id(sys::SPA_MEDIA_SUBTYPE_raw)))
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_format).unwrap().1,
            id(sys::SPA_VIDEO_FORMAT_BGRx)
        );
        assert_eq!(
            find(&pods[1], sys::SPA_FORMAT_VIDEO_format).unwrap().1,
            id(sys::SPA_VIDEO_FORMAT_RGBA)
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_size).unwrap().1,
            Value::Rectangle(Rectangle {
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_framerate).unwrap().1,
            Value::Fraction(Fraction { num: 0, denom: 1 }),
            "a variable rate"
        );
        let Some((_, Value::Choice(ChoiceValue::Fraction(Choice(_, range))))) =
            find(&pods[0], sys::SPA_FORMAT_VIDEO_maxFramerate)
        else {
            panic!("maxFramerate is not a choice of fractions");
        };
        assert_eq!(
            range,
            ChoiceEnum::Range {
                default: Fraction { num: 144, denom: 1 },
                min: Fraction { num: 1, denom: 1 },
                max: Fraction { num: 144, denom: 1 },
            }
        );
        // A memfd layout has no modifier, which a consumer that knows none could not take.
        assert_eq!(find(&pods[0], sys::SPA_FORMAT_VIDEO_modifier), None);
        // At least one frame a second.
        assert_eq!(enum_format(bgrx(), (8, 8), 0), enum_format(bgrx(), (8, 8), 1));
    }

    /// dma-buf layouts come first, each with its modifiers for the stream to choose among,
    /// and never INVALID; the memfd layouts follow.
    #[test]
    fn dmabuf_layouts_come_first_with_their_modifiers() {
        let (device, _) = nvidia((226 << 8) | 128);
        let offer = Offer {
            dmabuf: Some(DmabufOffer {
                device: Rc::new(device),
                formats: vec![
                    (bgrx(), vec![BLOCK_LINEAR, MOD_INVALID, 0]),
                    // Nothing left to offer: left out.
                    (bgra(), vec![MOD_INVALID]),
                ],
            }),
            shm: vec![bgrx(), bgra()],
            size: (64, 32),
            max_fps: 60,
        };
        assert_eq!(
            offer.dmabuf.as_ref().unwrap().modifiers(bgrx()),
            [BLOCK_LINEAR, MOD_INVALID, 0]
        );
        assert_eq!(
            offer
                .dmabuf
                .as_ref()
                .unwrap()
                .modifiers(formats::by_video(VideoFormat::RGBx).unwrap()),
            [0_u64; 0]
        );
        let pods = offer.enum_formats();
        assert_eq!(pods.len(), 3, "one dma-buf layout and two memfd ones");
        assert_eq!(
            find(&pods[0], sys::SPA_FORMAT_VIDEO_format).unwrap().1,
            id(sys::SPA_VIDEO_FORMAT_BGRx)
        );
        let (flags, value) = find(&pods[0], sys::SPA_FORMAT_VIDEO_modifier).expect("a modifier");
        assert_eq!(flags, PodPropFlags::MANDATORY | PodPropFlags::DONT_FIXATE);
        assert_eq!(
            value,
            Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: BLOCK_LINEAR as i64,
                    alternatives: vec![BLOCK_LINEAR as i64, 0],
                }
            ))),
            "INVALID left out"
        );
        // The rest is what a memfd layout says.
        let mut object = parse(&pods[0]);
        object
            .properties
            .retain(|property| property.key != sys::SPA_FORMAT_VIDEO_modifier);
        assert_eq!(object, enum_format(bgrx(), (64, 32), 60));
        for pod in &pods[1..] {
            assert_eq!(find(pod, sys::SPA_FORMAT_VIDEO_modifier), None);
        }
        assert_eq!(offer.shm_only().enum_formats(), pods[1..]);
        assert!(dmabuf_enum_format(bgrx(), (64, 32), 60, &[]).is_none());

        // Once the stream chose: that modifier alone, which the consumer must take as it is.
        let fixated = serialize(&fixated_format(bgrx(), (64, 32), 60, BLOCK_LINEAR));
        assert_eq!(
            find(&fixated, sys::SPA_FORMAT_VIDEO_modifier),
            Some((PodPropFlags::MANDATORY, Value::Long(BLOCK_LINEAR as i64)))
        );
        assert_eq!(parse(&fixated).id, sys::SPA_PARAM_EnumFormat);
    }

    #[test]
    fn shm_buffers_are_memfds_of_whole_frames() {
        let negotiated = Negotiated {
            format: bgrx(),
            size: (1920, 1080),
            max_fps: Some(60),
            modifier: None,
        };
        assert_eq!((negotiated.stride(), negotiated.data_len()), (7680, 7680 * 1080));
        let bytes = serialize(&shm_buffers(&negotiated, BUFFERS));
        let object = parse(&bytes);
        assert_eq!(
            (object.type_, object.id),
            (sys::SPA_TYPE_OBJECT_ParamBuffers, sys::SPA_PARAM_Buffers)
        );
        let value = |key| find(&bytes, key).unwrap().1;
        assert_eq!(
            value(sys::SPA_PARAM_BUFFERS_buffers),
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 3,
                    min: 2,
                    max: 8
                }
            )))
        );
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_blocks), Value::Int(1));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_size), Value::Int(7680 * 1080));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_stride), Value::Int(7680));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_align), Value::Int(16));
        let Value::Choice(ChoiceValue::Int(Choice(_, ChoiceEnum::Flags { default, flags }))) =
            value(sys::SPA_PARAM_BUFFERS_dataType)
        else {
            panic!("dataType is not a choice of flags");
        };
        assert_eq!(default, 1 << sys::SPA_DATA_MemFd, "memfds only");
        assert!(flags.is_empty());
    }

    /// dma-bufs: a block per plane, and the size and stride left to the allocator.
    #[test]
    fn dmabuf_buffers_have_a_block_per_plane() {
        let bytes = serialize(&dmabuf_buffers(2, BUFFERS));
        let value = |key| find(&bytes, key).map(|(_, value)| value);
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_blocks), Some(Value::Int(2)));
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_size), None);
        assert_eq!(value(sys::SPA_PARAM_BUFFERS_stride), None);
        assert_eq!(
            value(sys::SPA_PARAM_BUFFERS_dataType),
            Some(Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags {
                    default: 1 << sys::SPA_DATA_DmaBuf,
                    flags: Vec::new(),
                }
            )))),
            "dma-bufs only"
        );
        assert_eq!(
            serialize(&dmabuf_buffers(0, BUFFERS)),
            serialize(&dmabuf_buffers(1, BUFFERS)),
            "at least one"
        );

        let negotiated = Negotiated {
            format: bgrx(),
            size: (64, 32),
            max_fps: None,
            modifier: Some(BLOCK_LINEAR),
        };
        let after = after_format(&negotiated, 1, false, 0);
        assert_eq!(after.len(), 4);
        assert_eq!(after[0], serialize(&dmabuf_buffers(1, BUFFERS)));
        let shm = Negotiated {
            modifier: None,
            ..negotiated
        };
        assert_eq!(after_format(&shm, 1, false, 0)[0], serialize(&shm_buffers(&shm, BUFFERS)));
    }

    #[test]
    fn metas_are_the_header_damage_and_transform() {
        let metas: Vec<Vec<u8>> = metas(false).iter().map(serialize).collect();
        let types: Vec<Value> = metas
            .iter()
            .map(|bytes| find(bytes, sys::SPA_PARAM_META_type).unwrap().1)
            .collect();
        assert_eq!(
            types,
            [
                sys::SPA_META_Header,
                sys::SPA_META_VideoDamage,
                sys::SPA_META_VideoTransform
            ]
            .map(id)
        );
        for bytes in &metas {
            let object = parse(bytes);
            assert_eq!(
                (object.type_, object.id),
                (sys::SPA_TYPE_OBJECT_ParamMeta, sys::SPA_PARAM_Meta)
            );
        }
        assert_eq!(find(&metas[0], sys::SPA_PARAM_META_size).unwrap().1, Value::Int(32));
        assert_eq!(
            find(&metas[1], sys::SPA_PARAM_META_size).unwrap().1,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 16 * 16,
                    min: 16,
                    max: 16 * 16
                }
            ))),
            "16-byte regions, up to 16"
        );
        assert_eq!(find(&metas[2], sys::SPA_PARAM_META_size).unwrap().1, Value::Int(4));

        let negotiated = Negotiated {
            format: bgrx(),
            size: (4, 4),
            max_fps: None,
            modifier: None,
        };
        let after = after_format(&negotiated, 1, false, 0);
        assert_eq!(after.len(), 4);
        assert_eq!(parse(&after[0]).id, sys::SPA_PARAM_Buffers, "the buffers first");
        assert_eq!(pods(&after).len(), 4);
    }

    /// The Metadata cursor mode asks for the pointer too, with room for a 256 × 256 image after
    /// the two headers, fixed: a range would settle on the consumer's default.
    #[test]
    fn the_metadata_cursor_mode_asks_for_the_pointer() {
        let with: Vec<Vec<u8>> = metas(true).iter().map(serialize).collect();
        let without: Vec<Vec<u8>> = metas(false).iter().map(serialize).collect();
        assert_eq!(with.len(), 4);
        assert_eq!(with[..3], without[..], "the others unchanged");
        assert_eq!(
            find(&with[3], sys::SPA_PARAM_META_type).unwrap().1,
            id(sys::SPA_META_Cursor)
        );
        // spa_meta_cursor is 28 bytes, spa_meta_bitmap 20.
        assert_eq!(
            find(&with[3], sys::SPA_PARAM_META_size).unwrap().1,
            Value::Int(28 + 20 + 256 * 256 * 4)
        );

        let negotiated = Negotiated {
            format: bgrx(),
            size: (4, 4),
            max_fps: None,
            modifier: None,
        };
        let after = after_format(&negotiated, 1, true, 0);
        assert_eq!(after.len(), 5);
        assert_eq!(after[4], with[3]);
        // One more buffer than without, for the pointer alone while Skarn holds one, the
        // consumer one and one is on its way back.
        assert_eq!(after[0], serialize(&shm_buffers(&negotiated, POINTER_BUFFERS)));
        assert_eq!(
            find(&after[0], sys::SPA_PARAM_BUFFERS_buffers).unwrap().1,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Range {
                    default: 4,
                    min: 3,
                    max: 8
                }
            )))
        );
        // A stream that ran out of buffers asks for more, never for more than it takes.
        assert_eq!(buffer_count(false, 0), BUFFERS);
        assert_eq!(buffer_count(false, 1), (4, 2, 8));
        assert_eq!(buffer_count(true, 2), (6, 3, 8));
        assert_eq!(buffer_count(true, 40), (8, 3, 8));
        assert_eq!(
            after_format(&negotiated, 1, true, 2)[0],
            serialize(&shm_buffers(&negotiated, (6, 3, 8)))
        );
    }

    /// The format a consumer sends back, as PipeWire's own pod builder would, with `modifier`
    /// flagged as given.
    fn chosen_with(
        video: u32,
        size: (u32, u32),
        max: Option<Fraction>,
        modifier: Option<(PropertyFlags, Value)>,
    ) -> Vec<u8> {
        let mut properties = vec![
            property(sys::SPA_FORMAT_mediaType, id(sys::SPA_MEDIA_TYPE_video)),
            property(sys::SPA_FORMAT_mediaSubtype, id(sys::SPA_MEDIA_SUBTYPE_raw)),
            property(sys::SPA_FORMAT_VIDEO_format, id(video)),
            property(
                sys::SPA_FORMAT_VIDEO_size,
                Value::Rectangle(Rectangle {
                    width: size.0,
                    height: size.1,
                }),
            ),
            property(
                sys::SPA_FORMAT_VIDEO_framerate,
                Value::Fraction(Fraction { num: 0, denom: 1 }),
            ),
        ];
        if let Some(max) = max {
            properties.push(property(sys::SPA_FORMAT_VIDEO_maxFramerate, Value::Fraction(max)));
        }
        if let Some((flags, value)) = modifier {
            properties.push(Property {
                key: sys::SPA_FORMAT_VIDEO_modifier,
                flags,
                value,
            });
        }
        serialize(&Object {
            type_: sys::SPA_TYPE_OBJECT_Format,
            id: sys::SPA_PARAM_Format,
            properties,
        })
    }

    fn chosen(video: u32, size: (u32, u32), max: Option<Fraction>) -> Vec<u8> {
        chosen_with(video, size, max, None)
    }

    #[test]
    fn a_chosen_format_is_read_back() {
        let pod = chosen(
            sys::SPA_VIDEO_FORMAT_BGRA,
            (640, 480),
            Some(Fraction { num: 60, denom: 1 }),
        );
        let negotiated = fixed(&pod).unwrap();
        assert_eq!(negotiated.format.video, VideoFormat::BGRA);
        assert_eq!((negotiated.size, negotiated.max_fps), ((640, 480), Some(60)));
        assert_eq!(negotiated.modifier, None, "memfds");

        // 30000/1001 is just under 30: rounded up, so the pace never falls below it.
        let pod = chosen(
            sys::SPA_VIDEO_FORMAT_RGBx,
            (8, 2),
            Some(Fraction {
                num: 30000,
                denom: 1001,
            }),
        );
        let negotiated = fixed(&pod).unwrap();
        assert_eq!(negotiated.format.video, VideoFormat::RGBx);
        assert_eq!(negotiated.max_fps, Some(30));

        let pod = chosen(sys::SPA_VIDEO_FORMAT_BGRx, (8, 2), None);
        assert_eq!(fixed(&pod).unwrap().max_fps, None);
    }

    /// A dma-buf layout comes back first with the modifiers both sides take, for the stream to
    /// choose, then with the one it chose.
    #[test]
    fn a_chosen_modifier_is_read_back() {
        let list = |modifiers: &[u64]| {
            Value::Choice(ChoiceValue::Long(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: modifiers[0] as i64,
                    alternatives: modifiers.iter().map(|modifier| *modifier as i64).collect(),
                },
            )))
        };
        let open = PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE;
        let pod = chosen_with(
            sys::SPA_VIDEO_FORMAT_BGRx,
            (64, 32),
            None,
            Some((open, list(&[BLOCK_LINEAR, MOD_INVALID, 0]))),
        );
        let Chosen::Modifiers(negotiated, candidates) = parse_format(Pod::from_bytes(&pod).unwrap()).unwrap() else {
            panic!("the stream chooses");
        };
        assert_eq!(candidates, [BLOCK_LINEAR, 0], "the default once, INVALID never");
        assert_eq!((negotiated.format, negotiated.modifier), (bgrx(), None));

        let pod = chosen_with(
            sys::SPA_VIDEO_FORMAT_BGRx,
            (64, 32),
            None,
            Some((PropertyFlags::MANDATORY, Value::Long(BLOCK_LINEAR as i64))),
        );
        assert_eq!(fixed(&pod).unwrap().modifier, Some(BLOCK_LINEAR));
        // A single value in a choice is as fixed.
        let pod = chosen_with(
            sys::SPA_VIDEO_FORMAT_BGRx,
            (64, 32),
            None,
            Some((
                PropertyFlags::MANDATORY,
                Value::Choice(ChoiceValue::Long(Choice(ChoiceFlags::empty(), ChoiceEnum::None(0)))),
            )),
        );
        assert_eq!(fixed(&pod).unwrap().modifier, Some(0));
        // 10 bits a channel travel as dma-bufs.
        let pod = chosen_with(
            sys::SPA_VIDEO_FORMAT_xRGB_210LE,
            (64, 32),
            None,
            Some((PropertyFlags::MANDATORY, Value::Long(0))),
        );
        assert_eq!(fixed(&pod).unwrap().format.video, VideoFormat::xRGB_210LE);

        for (flags, value, error) in [
            (PropertyFlags::MANDATORY, Value::Long(MOD_INVALID as i64), "INVALID"),
            (open, list(&[MOD_INVALID]), "INVALID"),
            (PropertyFlags::MANDATORY, list(&[0, BLOCK_LINEAR]), "2 modifiers"),
            (PropertyFlags::MANDATORY, Value::Int(0), "64-bit"),
        ] {
            let pod = chosen_with(sys::SPA_VIDEO_FORMAT_BGRx, (64, 32), None, Some((flags, value)));
            let err = parse_format(Pod::from_bytes(&pod).unwrap()).unwrap_err();
            assert!(err.contains(error), "{err}");
        }
    }

    #[test]
    fn formats_the_portal_did_not_offer_are_refused() {
        let pod = chosen(sys::SPA_VIDEO_FORMAT_I420, (8, 8), None);
        let err = fixed(&pod).unwrap_err();
        assert!(err.contains("does not offer"), "{err}");
        // 10-bit layouts never travel through shm.
        let pod = chosen(sys::SPA_VIDEO_FORMAT_xRGB_210LE, (8, 8), None);
        assert!(fixed(&pod).is_err());
        let pod = chosen(sys::SPA_VIDEO_FORMAT_BGRx, (0, 8), None);
        assert!(fixed(&pod).unwrap_err().contains("0x8"));
        // Every 8-bit layout of the table is accepted.
        for format in FORMATS.iter().filter(|format| format.shm_capable()) {
            let pod = chosen(format.video.as_raw(), (8, 8), None);
            assert_eq!(fixed(&pod).unwrap().format, format);
        }
    }
}
