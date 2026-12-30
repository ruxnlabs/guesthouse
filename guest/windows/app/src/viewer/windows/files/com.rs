//! The OLE objects of a drag, made by hand, as windows-sys has none of COM's interfaces: each is a
//! `#[repr(C)]` struct whose first field points to its table of functions, laid out as the
//! interface's is in Windows' headers, base interfaces' functions first.
//!
//! - [`FileDrop`] is the IDataObject of a drag of files that starts here: what Windows Forms'
//!   DataObject holds for DataFormats.FileDrop, as CF_HDROP and "FileNameW". Others can't set data
//!   on it, as on that one.
//! - [`DropSource`] is the IDropSource of that drag, which decides when it ends.
//! - [`DropTarget`] is the IDropTarget of a window that takes no drop but learns what files a drag
//!   that comes onto it carries.
//!
//! The source and the target are statics, which live as long as the program, so their counts of
//! references are let be; a FileDrop and its formats' enumerators are counted and freed.

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_DVASPECT,
    DV_E_FORMATETC, DV_E_TYMED, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, OLE_E_ADVISENOTSUPPORTED,
    POINTL, S_FALSE, S_OK,
};
use windows_sys::Win32::System::Com::{DATADIR_GET, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
use windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows_sys::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::{CF_HDROP, DROPEFFECT_NONE, ReleaseStgMedium};
use windows_sys::Win32::System::SystemServices::{MK_LBUTTON, MK_MBUTTON, MK_RBUTTON};
use windows_sys::Win32::UI::Shell::DragQueryFileW;
use windows_sys::core::{BOOL, GUID, HRESULT};

type This = *mut c_void;

const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);
const IID_IENUMFORMATETC: GUID = GUID::from_u128(0x00000103_0000_0000_c000_000000000046);
const IID_IDROPSOURCE: GUID = GUID::from_u128(0x00000121_0000_0000_c000_000000000046);
const IID_IDROPTARGET: GUID = GUID::from_u128(0x00000122_0000_0000_c000_000000000046);
/// DROPFILES' size, after which the names start.
const DROPFILES_SIZE: u32 = 20;

#[repr(C)]
struct UnknownTable {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut This) -> HRESULT,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
}

#[repr(C)]
struct DataObjectTable {
    unknown: UnknownTable,
    get_data: unsafe extern "system" fn(This, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
    get_data_here: unsafe extern "system" fn(This, *const FORMATETC, *mut STGMEDIUM) -> HRESULT,
    query_get_data: unsafe extern "system" fn(This, *const FORMATETC) -> HRESULT,
    get_canonical_format_etc: unsafe extern "system" fn(This, *const FORMATETC, *mut FORMATETC) -> HRESULT,
    set_data: unsafe extern "system" fn(This, *const FORMATETC, *const STGMEDIUM, BOOL) -> HRESULT,
    enum_format_etc: unsafe extern "system" fn(This, u32, *mut This) -> HRESULT,
    d_advise: unsafe extern "system" fn(This, *const FORMATETC, u32, This, *mut u32) -> HRESULT,
    d_unadvise: unsafe extern "system" fn(This, u32) -> HRESULT,
    enum_d_advise: unsafe extern "system" fn(This, *mut This) -> HRESULT,
}

#[repr(C)]
struct EnumFormatsTable {
    unknown: UnknownTable,
    next: unsafe extern "system" fn(This, u32, *mut FORMATETC, *mut u32) -> HRESULT,
    skip: unsafe extern "system" fn(This, u32) -> HRESULT,
    reset: unsafe extern "system" fn(This) -> HRESULT,
    clone: unsafe extern "system" fn(This, *mut This) -> HRESULT,
}

#[repr(C)]
struct DropSourceTable {
    unknown: UnknownTable,
    query_continue_drag: unsafe extern "system" fn(This, BOOL, u32) -> HRESULT,
    give_feedback: unsafe extern "system" fn(This, u32) -> HRESULT,
}

#[repr(C)]
struct DropTargetTable {
    unknown: UnknownTable,
    drag_enter: unsafe extern "system" fn(This, This, u32, POINTL, *mut u32) -> HRESULT,
    drag_over: unsafe extern "system" fn(This, u32, POINTL, *mut u32) -> HRESULT,
    drag_leave: unsafe extern "system" fn(This) -> HRESULT,
    drop: unsafe extern "system" fn(This, This, u32, POINTL, *mut u32) -> HRESULT,
}

/// Hands out `this` for the interfaces it has, counted once more.
///
/// # Safety
/// `this` is an object whose table starts with IUnknown's, and `out` is writable or null.
unsafe fn query(this: This, asked: *const GUID, out: *mut This, ours: &[GUID]) -> HRESULT {
    if out.is_null() || asked.is_null() {
        return E_POINTER;
    }
    // SAFETY: as the caller says.
    unsafe {
        let asked = &*asked;
        let same = |id: &GUID| {
            id.data1 == asked.data1
                && id.data2 == asked.data2
                && id.data3 == asked.data3
                && id.data4 == asked.data4
        };
        if same(&IID_IUNKNOWN) || ours.iter().any(same) {
            let table = *(this as *const *const UnknownTable);
            ((*table).add_ref)(this);
            *out = this;
            S_OK
        } else {
            *out = std::ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

/// A format of a drag's data, in an HGLOBAL as all of them are here.
fn format(clipboard_format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: clipboard_format,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT,
        lindex: -1,
        tymed: TYMED_HGLOBAL as u32,
    }
}

/// The bytes of CF_HDROP for these paths: DROPFILES, then each path in UTF-16 with a nul after it,
/// then one more nul, as Windows Forms makes them.
pub fn drop_files_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(DROPFILES_SIZE.to_le_bytes());
    // Where it was dropped, which isn't said, and that it isn't in a window's frame.
    bytes.extend([0u8; 12]);
    // The names are wide.
    bytes.extend(1u32.to_le_bytes());
    for path in paths {
        bytes.extend(path.as_os_str().encode_wide().chain([0]).flat_map(u16::to_le_bytes));
    }
    bytes.extend([0u8; 2]);
    bytes
}

/// The bytes of "FileNameW": the first path, in UTF-16 with a nul after it.
pub fn file_name_bytes(paths: &[PathBuf]) -> Vec<u8> {
    let first: Vec<u16> =
        paths.first().map(|path| path.as_os_str().encode_wide().collect()).unwrap_or_default();
    first.into_iter().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// A new HGLOBAL with these bytes in it, or null.
fn global_with(bytes: &[u8]) -> *mut c_void {
    // SAFETY: the memory is locked while it is written, and no more than it has is written.
    unsafe {
        let global = GlobalAlloc(GHND, bytes.len().max(1));
        if global.is_null() {
            return global;
        }
        let at = GlobalLock(global) as *mut u8;
        if !at.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), at, bytes.len());
            GlobalUnlock(global);
        }
        global
    }
}

/// The IDataObject of a drag of these files.
#[repr(C)]
pub struct FileDrop {
    table: &'static DataObjectTable,
    references: AtomicU32,
    /// CF_HDROP and "FileNameW", with their bytes.
    formats: Vec<(FORMATETC, Vec<u8>)>,
}

static FILE_DROP_TABLE: DataObjectTable = DataObjectTable {
    unknown: UnknownTable {
        query_interface: file_drop_query_interface,
        add_ref: file_drop_add_ref,
        release: file_drop_release,
    },
    get_data: file_drop_get_data,
    get_data_here: file_drop_get_data_here,
    query_get_data: file_drop_query_get_data,
    get_canonical_format_etc: file_drop_get_canonical_format_etc,
    set_data: file_drop_set_data,
    enum_format_etc: file_drop_enum_format_etc,
    d_advise: file_drop_d_advise,
    d_unadvise: file_drop_d_unadvise,
    enum_d_advise: file_drop_enum_d_advise,
};

impl FileDrop {
    /// A new one, counted once: hand it to [`release`] when done.
    pub fn made(paths: &[PathBuf]) -> This {
        let name: Vec<u16> = "FileNameW".encode_utf16().chain([0]).collect();
        // SAFETY: the name ends with a nul.
        let file_name = unsafe { RegisterClipboardFormatW(name.as_ptr()) } as u16;
        let mut formats = vec![(format(CF_HDROP), drop_files_bytes(paths))];
        if file_name != 0 {
            formats.push((format(file_name), file_name_bytes(paths)));
        }
        let drop = FileDrop { table: &FILE_DROP_TABLE, references: AtomicU32::new(1), formats };
        Box::into_raw(Box::new(drop)) as This
    }

    /// The bytes of the format asked for, or why there are none, as Windows Forms answers.
    fn find(&self, asked: &FORMATETC) -> Result<&[u8], HRESULT> {
        if asked.dwAspect != DVASPECT_CONTENT {
            return Err(DV_E_DVASPECT);
        }
        if asked.tymed & TYMED_HGLOBAL as u32 == 0 {
            return Err(DV_E_TYMED);
        }
        if asked.cfFormat == 0 {
            return Err(S_FALSE);
        }
        let found = self.formats.iter().find(|(format, _)| format.cfFormat == asked.cfFormat);
        found.map(|(_, bytes)| bytes.as_slice()).ok_or(DV_E_FORMATETC)
    }
}

/// Lets go of an object counted for whoever holds it.
///
/// # Safety
/// `this` is a COM object that reference is still counted on.
pub unsafe fn release(this: This) {
    // SAFETY: as the caller says.
    unsafe { ((**(this as *const *const UnknownTable)).release)(this) };
}

unsafe extern "system" fn file_drop_query_interface(
    this: This,
    asked: *const GUID,
    out: *mut This,
) -> HRESULT {
    // SAFETY: COM calls this on a FileDrop.
    unsafe { query(this, asked, out, &[IID_IDATAOBJECT]) }
}

unsafe extern "system" fn file_drop_add_ref(this: This) -> u32 {
    // SAFETY: COM calls this on a FileDrop that is alive.
    unsafe { (*(this as *const FileDrop)).references.fetch_add(1, Ordering::AcqRel) + 1 }
}

unsafe extern "system" fn file_drop_release(this: This) -> u32 {
    // SAFETY: COM calls this on a FileDrop that is alive, which the last release frees.
    unsafe {
        let left = (*(this as *const FileDrop)).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this as *mut FileDrop));
        }
        left
    }
}

unsafe extern "system" fn file_drop_get_data(
    this: This,
    asked: *const FORMATETC,
    medium: *mut STGMEDIUM,
) -> HRESULT {
    if asked.is_null() || medium.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM calls this on a FileDrop, with a format to read and a medium to fill.
    unsafe {
        let bytes = match (*(this as *const FileDrop)).find(&*asked) {
            Ok(bytes) => bytes,
            Err(S_FALSE) => return DV_E_FORMATETC,
            Err(why) => return why,
        };
        let global = global_with(bytes);
        if global.is_null() {
            return E_OUTOFMEMORY;
        }
        let medium = &mut *medium;
        medium.tymed = TYMED_HGLOBAL as u32;
        medium.u.hGlobal = global;
        medium.pUnkForRelease = std::ptr::null_mut();
        S_OK
    }
}

unsafe extern "system" fn file_drop_get_data_here(
    _: This,
    _: *const FORMATETC,
    _: *mut STGMEDIUM,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn file_drop_query_get_data(this: This, asked: *const FORMATETC) -> HRESULT {
    if asked.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM calls this on a FileDrop, with a format to read.
    match unsafe { (*(this as *const FileDrop)).find(&*asked) } {
        Ok(_) => S_OK,
        Err(why) => why,
    }
}

unsafe extern "system" fn file_drop_get_canonical_format_etc(
    _: This,
    _: *const FORMATETC,
    out: *mut FORMATETC,
) -> HRESULT {
    if !out.is_null() {
        // SAFETY: COM hands a format to write.
        unsafe { (*out).ptd = std::ptr::null_mut() };
    }
    DATA_S_SAMEFORMATETC
}

unsafe extern "system" fn file_drop_set_data(
    _: This,
    _: *const FORMATETC,
    _: *const STGMEDIUM,
    _: BOOL,
) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn file_drop_enum_format_etc(this: This, direction: u32, out: *mut This) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if direction != DATADIR_GET as u32 {
        return E_NOTIMPL;
    }
    // SAFETY: COM calls this on a FileDrop, with somewhere to put the enumerator.
    unsafe {
        let formats = (*(this as *const FileDrop)).formats.iter().map(|(format, _)| *format).collect();
        *out = Formats::made(formats, 0);
    }
    S_OK
}

unsafe extern "system" fn file_drop_d_advise(
    _: This,
    _: *const FORMATETC,
    _: u32,
    _: This,
    _: *mut u32,
) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn file_drop_d_unadvise(_: This, _: u32) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

unsafe extern "system" fn file_drop_enum_d_advise(_: This, _: *mut This) -> HRESULT {
    OLE_E_ADVISENOTSUPPORTED
}

/// The IEnumFORMATETC of a FileDrop's formats.
#[repr(C)]
struct Formats {
    table: &'static EnumFormatsTable,
    references: AtomicU32,
    formats: Vec<FORMATETC>,
    at: std::cell::Cell<usize>,
}

static FORMATS_TABLE: EnumFormatsTable = EnumFormatsTable {
    unknown: UnknownTable {
        query_interface: formats_query_interface,
        add_ref: formats_add_ref,
        release: formats_release,
    },
    next: formats_next,
    skip: formats_skip,
    reset: formats_reset,
    clone: formats_clone,
};

impl Formats {
    fn made(formats: Vec<FORMATETC>, at: usize) -> This {
        let formats =
            Formats { table: &FORMATS_TABLE, references: AtomicU32::new(1), formats, at: at.into() };
        Box::into_raw(Box::new(formats)) as This
    }
}

unsafe extern "system" fn formats_query_interface(this: This, asked: *const GUID, out: *mut This) -> HRESULT {
    // SAFETY: COM calls this on a Formats.
    unsafe { query(this, asked, out, &[IID_IENUMFORMATETC]) }
}

unsafe extern "system" fn formats_add_ref(this: This) -> u32 {
    // SAFETY: COM calls this on a Formats that is alive.
    unsafe { (*(this as *const Formats)).references.fetch_add(1, Ordering::AcqRel) + 1 }
}

unsafe extern "system" fn formats_release(this: This) -> u32 {
    // SAFETY: COM calls this on a Formats that is alive, which the last release frees.
    unsafe {
        let left = (*(this as *const Formats)).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(Box::from_raw(this as *mut Formats));
        }
        left
    }
}

unsafe extern "system" fn formats_next(
    this: This,
    wanted: u32,
    out: *mut FORMATETC,
    fetched: *mut u32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM calls this on a Formats, with room for as many formats as it wants.
    unsafe {
        let formats = &*(this as *const Formats);
        let at = formats.at.get();
        let given = (wanted as usize).min(formats.formats.len() - at);
        std::ptr::copy_nonoverlapping(formats.formats[at..].as_ptr(), out, given);
        formats.at.set(at + given);
        if !fetched.is_null() {
            *fetched = given as u32;
        }
        if given == wanted as usize { S_OK } else { S_FALSE }
    }
}

unsafe extern "system" fn formats_skip(this: This, count: u32) -> HRESULT {
    // SAFETY: COM calls this on a Formats.
    let formats = unsafe { &*(this as *const Formats) };
    let at = formats.at.get() + count as usize;
    formats.at.set(at.min(formats.formats.len()));
    if at <= formats.formats.len() { S_OK } else { S_FALSE }
}

unsafe extern "system" fn formats_reset(this: This) -> HRESULT {
    // SAFETY: COM calls this on a Formats.
    unsafe { (*(this as *const Formats)).at.set(0) };
    S_OK
}

unsafe extern "system" fn formats_clone(this: This, out: *mut This) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    // SAFETY: COM calls this on a Formats, with somewhere to put the copy.
    unsafe {
        let formats = &*(this as *const Formats);
        *out = Formats::made(formats.formats.clone(), formats.at.get());
    }
    S_OK
}

/// Whether a drag goes on, is dropped or is cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DragAction {
    Continue,
    Drop,
    Cancel,
}

/// The IDropSource of a drag: Windows Forms' own, whose drag is dropped when the buttons are let go
/// and cancelled by Escape, but `decide` has the last word each time Windows asks.
#[repr(C)]
pub struct DropSource {
    table: &'static DropSourceTable,
    decide: fn(DragAction) -> DragAction,
}

static DROP_SOURCE_TABLE: DropSourceTable = DropSourceTable {
    unknown: UnknownTable { query_interface: source_query_interface, add_ref: unchanged, release: unchanged },
    query_continue_drag: source_query_continue_drag,
    give_feedback: source_give_feedback,
};

impl DropSource {
    pub const fn new(decide: fn(DragAction) -> DragAction) -> Self {
        DropSource { table: &DROP_SOURCE_TABLE, decide }
    }

    pub fn as_com(&'static self) -> This {
        self as *const Self as This
    }
}

/// The count of a static, which is never freed.
unsafe extern "system" fn unchanged(_: This) -> u32 {
    1
}

unsafe extern "system" fn source_query_interface(this: This, asked: *const GUID, out: *mut This) -> HRESULT {
    // SAFETY: COM calls this on a DropSource.
    unsafe { query(this, asked, out, &[IID_IDROPSOURCE]) }
}

unsafe extern "system" fn source_query_continue_drag(this: This, escape: BOOL, keys: u32) -> HRESULT {
    let action = if escape != 0 {
        DragAction::Cancel
    } else if keys & (MK_LBUTTON | MK_RBUTTON | MK_MBUTTON) == 0 {
        DragAction::Drop
    } else {
        DragAction::Continue
    };
    // SAFETY: COM calls this on a DropSource.
    match unsafe { ((*(this as *const DropSource)).decide)(action) } {
        DragAction::Continue => S_OK,
        DragAction::Drop => DRAGDROP_S_DROP,
        DragAction::Cancel => DRAGDROP_S_CANCEL,
    }
}

unsafe extern "system" fn source_give_feedback(_: This, _: u32) -> HRESULT {
    DRAGDROP_S_USEDEFAULTCURSORS
}

/// The IDropTarget of a window that takes no drop, but hands `seen` the files of a drag that comes
/// onto it.
#[repr(C)]
pub struct DropTarget {
    table: &'static DropTargetTable,
    seen: fn(Vec<PathBuf>),
}

static DROP_TARGET_TABLE: DropTargetTable = DropTargetTable {
    unknown: UnknownTable { query_interface: target_query_interface, add_ref: unchanged, release: unchanged },
    drag_enter: target_drag_enter,
    drag_over: target_drag_over,
    drag_leave: target_drag_leave,
    drop: target_drop,
};

impl DropTarget {
    pub const fn new(seen: fn(Vec<PathBuf>)) -> Self {
        DropTarget { table: &DROP_TARGET_TABLE, seen }
    }

    pub fn as_com(&'static self) -> This {
        self as *const Self as This
    }
}

unsafe extern "system" fn target_query_interface(this: This, asked: *const GUID, out: *mut This) -> HRESULT {
    // SAFETY: COM calls this on a DropTarget.
    unsafe { query(this, asked, out, &[IID_IDROPTARGET]) }
}

/// Takes nothing.
///
/// # Safety
/// `effect` is writable or null.
unsafe fn refuse(effect: *mut u32) -> HRESULT {
    if !effect.is_null() {
        // SAFETY: as the caller says.
        unsafe { *effect = DROPEFFECT_NONE };
    }
    S_OK
}

unsafe extern "system" fn target_drag_enter(
    this: This,
    data: This,
    _: u32,
    _: POINTL,
    effect: *mut u32,
) -> HRESULT {
    // SAFETY: COM calls this on a DropTarget, with the drag's IDataObject.
    unsafe {
        if let Some(paths) = files_of(data) {
            ((*(this as *const DropTarget)).seen)(paths);
        }
        refuse(effect)
    }
}

unsafe extern "system" fn target_drag_over(_: This, _: u32, _: POINTL, effect: *mut u32) -> HRESULT {
    // SAFETY: COM hands an effect to write.
    unsafe { refuse(effect) }
}

unsafe extern "system" fn target_drag_leave(_: This) -> HRESULT {
    S_OK
}

unsafe extern "system" fn target_drop(_: This, _: This, _: u32, _: POINTL, effect: *mut u32) -> HRESULT {
    // SAFETY: COM hands an effect to write.
    unsafe { refuse(effect) }
}

/// Extracts the paths stored in a `CF_HDROP` global memory handle.
///
/// # Safety
/// `files` must be a valid `HDROP` / `HGLOBAL` containing a `DROPFILES` structure.
pub(super) unsafe fn hdrop_paths(files: *mut c_void) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    // SAFETY: caller guarantees `files` is a valid HDROP; each name is read into room for it and its nul.
    unsafe {
        let count = DragQueryFileW(files, u32::MAX, std::ptr::null_mut(), 0);
        for index in 0..count {
            let length = DragQueryFileW(files, index, std::ptr::null_mut(), 0) as usize;
            let mut name = vec![0u16; length + 1];
            let length = DragQueryFileW(files, index, name.as_mut_ptr(), name.len() as u32) as usize;
            paths.push(PathBuf::from(OsString::from_wide(&name[..length.min(name.len())])));
        }
    }
    paths
}

/// The files a drag's data carries as CF_HDROP, if it carries any that way.
///
/// # Safety
/// `data` is an IDataObject, or null.
unsafe fn files_of(data: This) -> Option<Vec<PathBuf>> {
    if data.is_null() {
        return None;
    }
    let asked = format(CF_HDROP);
    // SAFETY: an IDataObject's table is laid out as DataObjectTable; the medium it fills is let go
    // once its files are read.
    unsafe {
        let table = &**(data as *const *const DataObjectTable);
        if (table.query_get_data)(data, &asked) != S_OK {
            return None;
        }
        let mut medium: STGMEDIUM = std::mem::zeroed();
        if (table.get_data)(data, &asked, &mut medium) < 0 {
            return None;
        }
        let mut paths = Vec::new();
        if medium.tymed == TYMED_HGLOBAL as u32 {
            paths = hdrop_paths(medium.u.hGlobal);
        }
        ReleaseStgMedium(&mut medium);
        Some(paths)
    }
}
