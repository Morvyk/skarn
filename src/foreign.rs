//! xdg-foreign: how an application names its window to another process.
//!
//! An application that asks the portal for a file dialog or a screencast names the window it asks
//! from, so that the dialog can go over it. A Wayland client cannot name one of its surfaces to
//! another process by itself. With `zxdg_exporter_v2` it exports its toplevel and gets a handle, a
//! string Skarn makes up, which it passes on: to the portal as `parent_window = "wayland:HANDLE"`,
//! which Skarn looks up ([`ForeignState::surface_for_handle`], for [`crate::portal::parent`]), or
//! to another client, which imports the handle with `zxdg_importer_v2` and makes one of its own
//! toplevels a child of the exported one (`set_parent_of`). xdg-desktop-portal-gtk parents the
//! dialogs of the portals it serves that way.
//!
//! # Why this is implemented here
//!
//! Smithay 0.7 implements xdg-foreign (`smithay::wayland::xdg_foreign`), but keeps its table
//! private, so a handle cannot be looked up, which is all the portal needs. It also speaks only
//! v2, exports any surface, keeps a handle after its surface is gone and never tells an import
//! that its handle died. This is a port of it with those fixed, and v1 on the same table: GTK 3
//! exports and imports with v1, GTK 4 prefers v2 and Qt 6 speaks only v2, so a handle exported
//! through one version can be imported through the other.
//!
//! # Handles
//!
//! A handle is [`HANDLE_LEN`] characters of `[A-Za-z0-9]` from the kernel's random numbers, about
//! 190 bits: it cannot be guessed, so holding one is the permission to use the window as a
//! parent, as the protocol intends. A surface exported twice has two handles. A handle lives until
//! its `xdg_exported` is destroyed or its surface is, whichever comes first (a client that goes
//! away destroys both). Its imports are then told (`destroyed`) and the parents they set are taken
//! back. An import of a handle Skarn does not have, never made or dead already, is told at once.
//!
//! # Parents
//!
//! `set_parent_of` makes a toplevel of the importing client a child of the exported toplevel, as
//! `xdg_toplevel.set_parent` would with one of its own: it sets the child's parent, and the shell
//! hears of it ([`XdgShellHandler::parent_changed`]). The relationship belongs to the import:
//! destroying the import, or the handle dying, takes it back, unless the child has been given
//! another parent since. A toplevel has one parent, so a later `set_parent_of` of the same child
//! replaces an earlier one, through whichever import.
//!
//! # Errors
//!
//! GTK and Qt end the application on a protocol error, so only what the protocol forbids is one:
//!
//! | Request                                                       | Error                              |
//! |---------------------------------------------------------------|------------------------------------|
//! | v2 `export_toplevel` of a surface that is not an xdg_toplevel | `zxdg_exporter_v2.invalid_surface` |
//! | v1 `export` of a surface without a role                       | code 0 on `zxdg_exporter_v1`       |
//! | v2 `set_parent_of` of a surface that is not an xdg_toplevel   | `zxdg_imported_v2.invalid_surface` |
//! | v1 `set_parent_of` of a surface that is not an xdg_toplevel   | code 0 on `zxdg_imported_v1`       |
//!
//! v1 defines no error codes; 0 is what mutter posts there (`wl_display`'s `invalid_object`),
//! and the same number as v2's. v1 exports any surface with a role, as the design of the portal
//! asks: a GTK 3 export is its toplevel's surface, and the window of any other is found through
//! the surface tree. A surface counts as an xdg_toplevel once it has the role, even after its
//! `xdg_toplevel` object is gone (a role is for good), so a toolkit that tears a window down while
//! an export or an import of it is on its way is not ended for it.
//!
//! Everything else is ignored rather than refused: `set_parent_of` through an import whose handle
//! died (its client has not read `destroyed` yet), and a parent that is not a toplevel (a v1
//! export of a popup or subsurface) or would make a loop (the child is already, through other
//! imports, an ancestor of the exported toplevel). Smithay posts `invalid_surface` for the last
//! two, but neither client did anything the protocol forbids, nor could it know.
//!
//! # Who sees it
//!
//! Every client, sandboxed ones included: a Flatpak application exports its window for the portal,
//! which is what the protocol is for, and an import needs a handle, which only the exporting
//! client can give out.
//!
//! # The compositor's side
//!
//! The dispatch is generic over the compositor state through [`ForeignHandler`], and the table's
//! bookkeeping is generic over what it holds, so the tests (`src/foreign/tests.rs`) drive both
//! without Skarn. [`crate::delegate_foreign!`] delegates the protocol's objects to
//! [`ForeignState`].

use std::collections::HashMap;

use rustix::{
    io::Errno,
    rand::{getrandom, GetRandomFlags},
};
use smithay::{
    reexports::{
        wayland_protocols::xdg::foreign::{
            zv1::server::{
                zxdg_exported_v1::{self, ZxdgExportedV1},
                zxdg_exporter_v1::{self, ZxdgExporterV1},
                zxdg_imported_v1::{self, ZxdgImportedV1},
                zxdg_importer_v1::{self, ZxdgImporterV1},
            },
            zv2::server::{
                zxdg_exported_v2::{self, ZxdgExportedV2},
                zxdg_exporter_v2::{self, ZxdgExporterV2},
                zxdg_imported_v2::{self, ZxdgImportedV2},
                zxdg_importer_v2::{self, ZxdgImporterV2},
            },
        },
        wayland_server::{
            backend::ClientId, protocol::wl_surface::WlSurface, Client, DataInit, Dispatch, DisplayHandle,
            GlobalDispatch, New, Resource,
        },
    },
    wayland::{
        compositor,
        shell::{
            is_toplevel_equivalent, is_valid_parent,
            xdg::{XdgShellHandler, XdgToplevelSurfaceData},
        },
    },
};
use tracing::{debug, error};

use crate::state::Skarn;

#[cfg(test)]
mod tests;

/// Version of the four globals: each interface of both protocols has only version 1.
const VERSION: u32 = 1;

/// How many characters a handle has.
const HANDLE_LEN: usize = 32;

/// What a handle is made of.
const HANDLE_ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Random bytes from this one up are skipped: it is the largest multiple of 62 a byte holds, so
/// each character is drawn from exactly four byte values and all of them are equally likely.
const HANDLE_BYTE_LIMIT: u8 = 248;

/// The error v1 posts where v2 has `invalid_surface` (see the [module docs](self)).
const V1_INVALID_SURFACE: u32 = 0;

/// The handles Skarn has given out, and what they name.
#[derive(Debug, Default)]
pub struct ForeignState {
    table: Table<WlSurface, Imported>,
}

impl ForeignState {
    /// An empty table, and the four globals: the exporter and the importer of v2 and of v1.
    pub fn new(dh: &DisplayHandle) -> Self {
        create_globals::<Skarn>(dh);
        ForeignState::default()
    }

    /// The surface its client exported as `handle`, while the handle lives: a toplevel's surface
    /// (v2), or any surface with a role (v1). The caller finds its window through the surface
    /// tree.
    pub fn surface_for_handle(&self, handle: &str) -> Option<WlSurface> {
        self.table.surface(handle).filter(|surface| surface.is_alive()).cloned()
    }
}

/// What xdg-foreign needs of the compositor state: its table, the dispatch of the objects, and
/// the shell, which hears of the parents imports set.
pub trait ForeignHandler:
    XdgShellHandler
    + GlobalDispatch<ZxdgExporterV2, ()>
    + Dispatch<ZxdgExporterV2, ()>
    + GlobalDispatch<ZxdgImporterV2, ()>
    + Dispatch<ZxdgImporterV2, ()>
    + Dispatch<ZxdgExportedV2, ExportedData>
    + Dispatch<ZxdgImportedV2, ImportedData>
    + GlobalDispatch<ZxdgExporterV1, ()>
    + Dispatch<ZxdgExporterV1, ()>
    + GlobalDispatch<ZxdgImporterV1, ()>
    + Dispatch<ZxdgImporterV1, ()>
    + Dispatch<ZxdgExportedV1, ExportedData>
    + Dispatch<ZxdgImportedV1, ImportedData>
    + 'static
{
    /// The table.
    fn foreign_state(&mut self) -> &mut ForeignState;
}

impl ForeignHandler for Skarn {
    fn foreign_state(&mut self) -> &mut ForeignState {
        &mut self.foreign
    }
}

/// Creates the four globals, shown to every client (see the [module docs](self)).
fn create_globals<D: ForeignHandler>(dh: &DisplayHandle) {
    dh.create_global::<D, ZxdgExporterV2, _>(VERSION, ());
    dh.create_global::<D, ZxdgImporterV2, _>(VERSION, ());
    dh.create_global::<D, ZxdgExporterV1, _>(VERSION, ());
    dh.create_global::<D, ZxdgImporterV1, _>(VERSION, ());
}

/*
 * Handles
 */

/// A new handle: [`HANDLE_LEN`] characters of [`HANDLE_ALPHABET`] drawn from the kernel's random
/// numbers. Empty, which names nothing, if the kernel has none to give, which Linux never does
/// for a valid buffer: the export then works but cannot be looked up or imported.
fn new_handle() -> String {
    let mut handle = String::with_capacity(HANDLE_LEN);
    // Enough for a handle unless more than a few of the bytes are skipped.
    let mut bytes = [0; HANDLE_LEN + 8];
    while handle.len() < HANDLE_LEN {
        if let Err(err) = fill_random(&mut bytes) {
            error!("no random numbers for an xdg-foreign handle: {err}");
            return String::new();
        }
        push_handle_chars(&mut handle, &bytes);
    }
    handle
}

/// Fills `buf` with random bytes from `getrandom(2)`, which only waits at boot, until the kernel
/// has gathered its first entropy.
fn fill_random(buf: &mut [u8]) -> rustix::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match getrandom(&mut buf[filled..], GetRandomFlags::empty()) {
            Ok(read) => filled += read,
            Err(Errno::INTR) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Appends the characters the random `bytes` stand for to `handle`, until it has [`HANDLE_LEN`];
/// bytes from [`HANDLE_BYTE_LIMIT`] up stand for none.
fn push_handle_chars(handle: &mut String, bytes: &[u8]) {
    let chars = bytes
        .iter()
        .filter(|&&byte| byte < HANDLE_BYTE_LIMIT)
        .map(|&byte| char::from(HANDLE_ALPHABET[usize::from(byte) % HANDLE_ALPHABET.len()]));
    handle.extend(chars.take(HANDLE_LEN - handle.len()));
}

/*
 * The table
 */

/// Everything one handle names.
#[derive(Debug)]
struct Export<S, I> {
    /// The exported surface.
    surface: S,
    /// The imports of the handle, which are told when it dies.
    imports: Vec<I>,
    /// The toplevels imports of the handle made children of [`Export::surface`], each with the
    /// import that did.
    children: Vec<(S, I)>,
}

/// The handles and what they name. Generic over the surfaces `S` and the imports `I`, so that the
/// bookkeeping is tested without a display.
#[derive(Debug)]
struct Table<S, I> {
    exports: HashMap<String, Export<S, I>>,
}

impl<S, I> Default for Table<S, I> {
    fn default() -> Self {
        Table {
            exports: HashMap::new(),
        }
    }
}

impl<S: Clone + PartialEq, I: PartialEq> Table<S, I> {
    /// Records `surface` as exported under the new `handle`.
    fn export(&mut self, handle: String, surface: S) {
        let export = Export {
            surface,
            imports: Vec::new(),
            children: Vec::new(),
        };
        self.exports.insert(handle, export);
    }

    /// The surface exported under `handle`.
    fn surface(&self, handle: &str) -> Option<&S> {
        self.exports.get(handle).map(|export| &export.surface)
    }

    /// The handles `surface` is exported under.
    fn handles_of(&self, surface: &S) -> Vec<String> {
        self.exports
            .iter()
            .filter(|(_, export)| export.surface == *surface)
            .map(|(handle, _)| handle.clone())
            .collect()
    }

    /// Records `imported` as an import of `handle`. False when nothing is exported under it.
    fn import(&mut self, handle: &str, imported: I) -> bool {
        match self.exports.get_mut(handle) {
            Some(export) => {
                export.imports.push(imported);
                true
            }
            None => false,
        }
    }

    /// The surface `imported` imported as `handle`, while the handle lives.
    fn imported_surface(&self, handle: &str, imported: &I) -> Option<&S> {
        let export = self.exports.get(handle)?;
        export.imports.contains(imported).then_some(&export.surface)
    }

    /// Records that `imported`, an import of `handle`, made `child` a child of the exported
    /// surface. The relationship an import made for `child` before, through this handle or
    /// another, is forgotten: a toplevel has one parent.
    fn set_parent_of(&mut self, handle: &str, imported: I, child: S) {
        for export in self.exports.values_mut() {
            export.children.retain(|(other, _)| *other != child);
        }
        if let Some(export) = self.exports.get_mut(handle) {
            export.children.push((child, imported));
        }
    }

    /// Forgets the relationships of the children `keep` says no to.
    fn retain_children(&mut self, keep: impl Fn(&S) -> bool) {
        for export in self.exports.values_mut() {
            export.children.retain(|(child, _)| keep(child));
        }
    }

    /// Forgets `imported`, an import of `handle`. The exported surface and the children the
    /// import made, whose parents are to be taken back; `None` when the handle is dead, which
    /// took them back already.
    fn unimport(&mut self, handle: &str, imported: &I) -> Option<(S, Vec<S>)> {
        let export = self.exports.get_mut(handle)?;
        export.imports.retain(|other| other != imported);
        let mut children = Vec::new();
        export.children.retain(|(child, by)| {
            let mine = by == imported;
            if mine {
                children.push(child.clone());
            }
            !mine
        });
        Some((export.surface.clone(), children))
    }

    /// Ends `handle`: what it named, for its imports to be told and its children's parents to be
    /// taken back.
    fn revoke(&mut self, handle: &str) -> Option<Export<S, I>> {
        self.exports.remove(handle)
    }
}

/*
 * What the requests do
 */

/// An `xdg_imported` of either version.
#[derive(Clone, Debug, PartialEq)]
enum Imported {
    V1(ZxdgImportedV1),
    V2(ZxdgImportedV2),
}

impl Imported {
    /// Tells the client that its handle died: the object is inert from now on.
    fn destroyed(&self) {
        match self {
            Imported::V1(imported) => imported.destroyed(),
            Imported::V2(imported) => imported.destroyed(),
        }
    }

    /// Ends the client for a `set_parent_of` of a surface that is not an xdg_toplevel.
    fn post_invalid_surface(&self) {
        const MESSAGE: &str = "set_parent_of takes an xdg_toplevel's surface";
        match self {
            Imported::V1(imported) => imported.post_error(V1_INVALID_SURFACE, MESSAGE),
            Imported::V2(imported) => imported.post_error(zxdg_imported_v2::Error::InvalidSurface, MESSAGE),
        }
    }
}

/// User data of an `xdg_exported` of either version.
#[derive(Debug)]
pub struct ExportedData {
    /// Its handle; one that is not in the table (a refused export, or an empty handle) names
    /// nothing.
    handle: String,
}

/// User data of an `xdg_imported` of either version.
#[derive(Debug)]
pub struct ImportedData {
    /// The handle it imported, as the client sent it.
    handle: String,
}

/// Records `surface` as exported under `handle` (a new one). The first export of a surface
/// watches it, so that its handles die with it.
fn export<D: ForeignHandler>(state: &mut D, handle: &str, surface: &WlSurface) {
    if handle.is_empty() {
        return;
    }
    let first = compositor::with_states(surface, |states| {
        states.data_map.insert_if_missing_threadsafe(|| Watched)
    });
    if first {
        compositor::add_destruction_hook(surface, surface_destroyed::<D>);
    }
    state.foreign_state().table.export(handle.into(), surface.clone());
    debug!(surface = ?surface.id(), "surface exported");
}

/// Marks a surface whose destruction is watched ([`surface_destroyed`]).
struct Watched;

/// The destruction hook of an exported surface: every handle it was exported under dies with it.
fn surface_destroyed<D: ForeignHandler>(state: &mut D, surface: &WlSurface) {
    for handle in state.foreign_state().table.handles_of(surface) {
        revoke(state, &handle);
    }
}

/// Ends `handle` (its `xdg_exported` or its surface is gone): its imports are told, and the
/// parents they set are taken back.
fn revoke<D: ForeignHandler>(state: &mut D, handle: &str) {
    let Some(export) = state.foreign_state().table.revoke(handle) else {
        return;
    };
    debug!(surface = ?export.surface.id(), imports = export.imports.len(), "export revoked");
    for imported in &export.imports {
        imported.destroyed();
    }
    for (child, _) in &export.children {
        take_parent_back(state, child, &export.surface);
    }
}

/// Records `imported` as an import of `handle`, or tells it at once that the handle is dead.
fn import<D: ForeignHandler>(state: &mut D, handle: &str, imported: Imported) {
    if !state.foreign_state().table.import(handle, imported.clone()) {
        debug!(bytes = handle.len(), "import of an unknown handle");
        imported.destroyed();
    }
}

/// `set_parent_of` through `imported`, an import of `handle`: `child` becomes a child of the
/// exported surface (see the [module docs](self)).
fn set_parent_of<D: ForeignHandler>(state: &mut D, imported: Imported, handle: &str, child: WlSurface) {
    if !is_toplevel_equivalent(&child) {
        imported.post_invalid_surface();
        return;
    }
    let table = &mut state.foreign_state().table;
    // Dead: the client has not read `destroyed` yet.
    let Some(parent) = table.imported_surface(handle, &imported).cloned() else {
        return;
    };
    if !is_valid_parent(&child, &parent) {
        debug!(
            child = ?child.id(),
            parent = ?parent.id(),
            "set_parent_of ignored: the exported surface is no toplevel, or would be its own ancestor"
        );
        return;
    }
    table.retain_children(|other| other.is_alive());
    table.set_parent_of(handle, imported, child.clone());
    let changed = compositor::with_states(&child, |states| {
        let Some(mut role) = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok())
        else {
            return false;
        };
        let changed = role.parent.as_ref() != Some(&parent);
        role.parent = Some(parent.clone());
        changed
    });
    if changed {
        debug!(child = ?child.id(), parent = ?parent.id(), "toplevel parented through an import");
        parent_changed(state, &child);
    }
}

/// Forgets `imported`, an import of `handle` that was destroyed: the parents it set are taken
/// back.
fn unimport<D: ForeignHandler>(state: &mut D, handle: &str, imported: &Imported) {
    let Some((parent, children)) = state.foreign_state().table.unimport(handle, imported) else {
        return;
    };
    for child in &children {
        take_parent_back(state, child, &parent);
    }
}

/// Takes the parent `parent` back from `child`, unless the child is gone or has another parent
/// by now.
fn take_parent_back<D: ForeignHandler>(state: &mut D, child: &WlSurface, parent: &WlSurface) {
    if !child.is_alive() {
        return;
    }
    let taken = compositor::with_states(child, |states| {
        let Some(mut role) = states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok())
        else {
            return false;
        };
        if role.parent.as_ref() != Some(parent) {
            return false;
        }
        role.parent = None;
        true
    });
    if taken {
        debug!(child = ?child.id(), parent = ?parent.id(), "parent set through an import taken back");
        parent_changed(state, child);
    }
}

/// Tells the shell that the parent of the toplevel `surface` changed, as `xdg_toplevel.set_parent`
/// does. A surface whose `xdg_toplevel` is gone has no one to tell.
fn parent_changed<D: ForeignHandler>(state: &mut D, surface: &WlSurface) {
    let toplevel = state
        .xdg_shell_state()
        .toplevel_surfaces()
        .iter()
        .find(|toplevel| toplevel.wl_surface() == surface)
        .cloned();
    if let Some(toplevel) = toplevel {
        XdgShellHandler::parent_changed(state, toplevel);
    }
}

/*
 * Dispatch
 */

/// Every global binds the same way: the exporters and importers keep nothing of their own.
impl<I, D> GlobalDispatch<I, (), D> for ForeignState
where
    I: Resource + 'static,
    D: Dispatch<I, ()> + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<I>,
        _global_data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgExporterV2, (), D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        exporter: &ZxdgExporterV2,
        request: zxdg_exporter_v2::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_exporter_v2::Request::ExportToplevel { id, surface } => {
                let handle = new_handle();
                let exported = data_init.init(id, ExportedData { handle: handle.clone() });
                if !is_toplevel_equivalent(&surface) {
                    exporter.post_error(
                        zxdg_exporter_v2::Error::InvalidSurface,
                        "only an xdg_toplevel's surface can be exported",
                    );
                    return;
                }
                export(state, &handle, &surface);
                exported.handle(handle);
            }
            // The exports it made stay.
            zxdg_exporter_v2::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgExporterV1, (), D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        exporter: &ZxdgExporterV1,
        request: zxdg_exporter_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_exporter_v1::Request::Export { id, surface } => {
                let handle = new_handle();
                let exported = data_init.init(id, ExportedData { handle: handle.clone() });
                if compositor::get_role(&surface).is_none() {
                    exporter.post_error(V1_INVALID_SURFACE, "a surface without a role cannot be exported");
                    return;
                }
                export(state, &handle, &surface);
                exported.handle(handle);
            }
            // The exports it made stay.
            zxdg_exporter_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgExportedV2, ExportedData, D> for ForeignState {
    /// The one request is `destroy`, handled in `destroyed`, which a disconnect reaches as well.
    fn request(
        _state: &mut D,
        _client: &Client,
        _exported: &ZxdgExportedV2,
        _request: zxdg_exported_v2::Request,
        _data: &ExportedData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }

    fn destroyed(state: &mut D, _client: ClientId, _exported: &ZxdgExportedV2, data: &ExportedData) {
        revoke(state, &data.handle);
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgExportedV1, ExportedData, D> for ForeignState {
    /// The one request is `destroy`, handled in `destroyed`, which a disconnect reaches as well.
    fn request(
        _state: &mut D,
        _client: &Client,
        _exported: &ZxdgExportedV1,
        _request: zxdg_exported_v1::Request,
        _data: &ExportedData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }

    fn destroyed(state: &mut D, _client: ClientId, _exported: &ZxdgExportedV1, data: &ExportedData) {
        revoke(state, &data.handle);
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgImporterV2, (), D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        _importer: &ZxdgImporterV2,
        request: zxdg_importer_v2::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_importer_v2::Request::ImportToplevel { id, handle } => {
                let imported = data_init.init(id, ImportedData { handle: handle.clone() });
                import(state, &handle, Imported::V2(imported));
            }
            // The imports it made stay.
            zxdg_importer_v2::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgImporterV1, (), D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        _importer: &ZxdgImporterV1,
        request: zxdg_importer_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_importer_v1::Request::Import { id, handle } => {
                let imported = data_init.init(id, ImportedData { handle: handle.clone() });
                import(state, &handle, Imported::V1(imported));
            }
            // The imports it made stay.
            zxdg_importer_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgImportedV2, ImportedData, D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        imported: &ZxdgImportedV2,
        request: zxdg_imported_v2::Request,
        data: &ImportedData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_imported_v2::Request::SetParentOf { surface } => {
                set_parent_of(state, Imported::V2(imported.clone()), &data.handle, surface);
            }
            // Handled in `destroyed`, which a disconnect reaches as well.
            zxdg_imported_v2::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, imported: &ZxdgImportedV2, data: &ImportedData) {
        unimport(state, &data.handle, &Imported::V2(imported.clone()));
    }
}

impl<D: ForeignHandler> Dispatch<ZxdgImportedV1, ImportedData, D> for ForeignState {
    fn request(
        state: &mut D,
        _client: &Client,
        imported: &ZxdgImportedV1,
        request: zxdg_imported_v1::Request,
        data: &ImportedData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zxdg_imported_v1::Request::SetParentOf { surface } => {
                set_parent_of(state, Imported::V1(imported.clone()), &data.handle, surface);
            }
            // Handled in `destroyed`, which a disconnect reaches as well.
            zxdg_imported_v1::Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, imported: &ZxdgImportedV1, data: &ImportedData) {
        unimport(state, &data.handle, &Imported::V1(imported.clone()));
    }
}

/// Delegates the dispatch of both versions of xdg-foreign to [`ForeignState`]. The state
/// implements [`ForeignHandler`].
#[macro_export]
macro_rules! delegate_foreign {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_exporter_v2::ZxdgExporterV2: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_exporter_v2::ZxdgExporterV2: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_importer_v2::ZxdgImporterV2: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_importer_v2::ZxdgImporterV2: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_exporter_v1::ZxdgExporterV1: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_exporter_v1::ZxdgExporterV1: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_importer_v1::ZxdgImporterV1: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_importer_v1::ZxdgImporterV1: ()
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_exported_v2::ZxdgExportedV2: $crate::foreign::ExportedData
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv2::server::zxdg_imported_v2::ZxdgImportedV2: $crate::foreign::ImportedData
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_exported_v1::ZxdgExportedV1: $crate::foreign::ExportedData
        ] => $crate::foreign::ForeignState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::xdg::foreign::zv1::server::zxdg_imported_v1::ZxdgImportedV1: $crate::foreign::ImportedData
        ] => $crate::foreign::ForeignState);
    };
}

crate::delegate_foreign!(Skarn);
