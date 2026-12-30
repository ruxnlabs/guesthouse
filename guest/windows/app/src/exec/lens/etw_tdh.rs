//! Dynamic `System32\tdh.dll` decoder for `Microsoft-Windows-DxgKrnl` allocation events.
//!
//! Resolves `TdhGetEventInformation` and `TdhGetProperty` (plus optional `TdhGetPropertySize`)
//! via `LoadLibraryExW(L"tdh.dll", null, LOAD_LIBRARY_SEARCH_SYSTEM32)` and caches decoded
//! field metadata / verified byte offsets once per `(event_id, version, ptr_size)`.

#[cfg(windows)]
mod win_impl {
    use super::super::etw_parse::{
        DxgAllocKind, MAX_SANE_ALLOC_BYTES, ParsedVramAlloc, alloc_handle_field_priority,
        alloc_size_field_priority, dxgkrnl_alloc_event_kind, parse_dxgkrnl_alloc, read_le_uint,
    };
    use crate::broker::windows::sys::wide;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HMODULE};
    use windows_sys::Win32::System::Diagnostics::Etw::{
        EVENT_HEADER_FLAG_32_BIT_HEADER, EVENT_HEADER_FLAG_64_BIT_HEADER, EVENT_PROPERTY_INFO, EVENT_RECORD,
        PROPERTY_DATA_DESCRIPTOR, PropertyHasCustomSchema, PropertyParamCount, PropertyParamLength,
        PropertyStruct, TDH_CONTEXT, TDH_INTYPE_BOOLEAN, TDH_INTYPE_DOUBLE, TDH_INTYPE_FILETIME,
        TDH_INTYPE_FLOAT, TDH_INTYPE_GUID, TDH_INTYPE_HEXINT32, TDH_INTYPE_HEXINT64, TDH_INTYPE_INT8,
        TDH_INTYPE_INT16, TDH_INTYPE_INT32, TDH_INTYPE_INT64, TDH_INTYPE_POINTER, TDH_INTYPE_SIZET,
        TDH_INTYPE_UINT8, TDH_INTYPE_UINT16, TDH_INTYPE_UINT32, TDH_INTYPE_UINT64, TRACE_EVENT_INFO,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    const MAX_TEI_BYTES: usize = 65_536;
    const MAX_TEI_PROPS: usize = 128;

    type FnTdhGetEventInformation = unsafe extern "system" fn(
        *const EVENT_RECORD,
        u32,
        *const TDH_CONTEXT,
        *mut TRACE_EVENT_INFO,
        *mut u32,
    ) -> u32;
    type FnTdhGetProperty = unsafe extern "system" fn(
        *const EVENT_RECORD,
        u32,
        *const TDH_CONTEXT,
        u32,
        *const PROPERTY_DATA_DESCRIPTOR,
        u32,
        *mut u8,
    ) -> u32;
    type FnTdhGetPropertySize = unsafe extern "system" fn(
        *const EVENT_RECORD,
        u32,
        *const TDH_CONTEXT,
        u32,
        *const PROPERTY_DATA_DESCRIPTOR,
        *mut u32,
    ) -> u32;

    struct TdhApi {
        _module: HMODULE,
        get_event_information: FnTdhGetEventInformation,
        get_property: FnTdhGetProperty,
        get_property_size: Option<FnTdhGetPropertySize>,
    }

    // SAFETY: `TdhApi` holds immutable process-lifetime DLL function pointers.
    unsafe impl Send for TdhApi {}
    unsafe impl Sync for TdhApi {}

    #[derive(Clone)]
    enum FieldAccess {
        /// Verified direct byte slice offset + width (1/2/4/8) inside `EVENT_RECORD::UserData`.
        Fixed { offset: usize, width: u8 },
        /// Dynamic extraction via `TdhGetProperty` using cached NUL-terminated UTF-16 name.
        TdhByName { name_w: Vec<u16>, width: u8 },
    }

    #[derive(Clone)]
    enum CachedSchema {
        Ready { kind: DxgAllocKind, is_create: bool, handle: FieldAccess, size: Option<FieldAccess> },
        Fallback,
    }

    static TDH_API: OnceLock<Option<TdhApi>> = OnceLock::new();
    /// By the id, the version and the pointer size of an event.
    type Schemas = HashMap<(u16, u8, u8), CachedSchema>;

    static SCHEMA_CACHE: OnceLock<Mutex<Schemas>> = OnceLock::new();

    fn load_tdh_api() -> Option<TdhApi> {
        let name = wide("tdh.dll");
        // SAFETY: loads strictly from `%SystemRoot%\System32`.
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return None;
        }
        unsafe fn proc<T>(module: HMODULE, name: &[u8]) -> Option<T> {
            // SAFETY: `name` is NUL-terminated ASCII and `module` is a live HMODULE.
            let ptr = unsafe { GetProcAddress(module, name.as_ptr()) }?;
            // SAFETY: caller matches the exact Windows `tdh.dll` ABI signature.
            Some(unsafe { std::mem::transmute_copy(&ptr) })
        }
        // SAFETY: symbol names match the exact `tdh.dll` exported signatures.
        unsafe {
            Some(TdhApi {
                _module: module,
                get_event_information: proc(module, b"TdhGetEventInformation\0")?,
                get_property: proc(module, b"TdhGetProperty\0")?,
                get_property_size: proc(module, b"TdhGetPropertySize\0"),
            })
        }
    }

    fn tdh_api() -> Option<&'static TdhApi> {
        TDH_API.get_or_init(load_tdh_api).as_ref()
    }

    fn schema_cache() -> &'static Mutex<Schemas> {
        SCHEMA_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Decodes a `Microsoft-Windows-DxgKrnl` allocation event across Win11 versions `0..=4`
    /// using cached `tdh.dll` metadata/offsets, falling back to `parse_dxgkrnl_alloc` if TDH
    /// is unavailable.
    pub fn decode_dxgkrnl_alloc(
        rec: &EVENT_RECORD,
        event_id: u16,
        version: u8,
        user_data: &[u8],
    ) -> Option<ParsedVramAlloc> {
        if version > 4 {
            return None;
        }
        let (kind, is_create) = dxgkrnl_alloc_event_kind(event_id)?;
        let Some(api) = tdh_api() else {
            return parse_dxgkrnl_alloc(event_id, version, user_data);
        };
        let ptr_size = event_ptr_size(rec);
        let key = (event_id, version, ptr_size);

        let cached = {
            let map = schema_cache().lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        let schema = match cached {
            Some(schema) => schema,
            None => {
                let discovered = discover_schema(api, rec, event_id, kind, is_create, ptr_size, user_data);
                let mut map = schema_cache().lock().unwrap_or_else(|e| e.into_inner());
                map.entry(key).or_insert_with(|| discovered.clone());
                discovered
            }
        };

        match schema {
            CachedSchema::Ready { kind, is_create, handle, size } => {
                let h = extract_field(api, rec, user_data, &handle)?;
                if h == 0 {
                    return None;
                }
                if is_create {
                    let bytes = if event_id == 33 {
                        size.as_ref()
                            .and_then(|size_access| extract_field(api, rec, user_data, size_access))
                            .unwrap_or(0)
                    } else {
                        extract_field(api, rec, user_data, size.as_ref()?)?
                    };
                    if bytes > MAX_SANE_ALLOC_BYTES || (bytes == 0 && event_id != 33) {
                        return None;
                    }
                    Some(ParsedVramAlloc { kind, event_id, handle: h, bytes, is_create: true })
                } else {
                    let bytes = size
                        .as_ref()
                        .and_then(|size_access| extract_field(api, rec, user_data, size_access))
                        .filter(|&b| b <= MAX_SANE_ALLOC_BYTES)
                        .unwrap_or(0);
                    Some(ParsedVramAlloc { kind, event_id, handle: h, bytes, is_create: false })
                }
            }
            CachedSchema::Fallback => parse_dxgkrnl_alloc(event_id, version, user_data),
        }
    }

    fn event_ptr_size(rec: &EVENT_RECORD) -> u8 {
        let flags = u32::from(rec.EventHeader.Flags);
        if (flags & EVENT_HEADER_FLAG_32_BIT_HEADER) != 0 {
            4
        } else if (flags & EVENT_HEADER_FLAG_64_BIT_HEADER) != 0 {
            8
        } else {
            size_of::<usize>() as u8
        }
    }

    struct DiscoveredField {
        priority: u8,
        name_w: Vec<u16>,
        fixed_offset: Option<usize>,
        width: u8,
    }

    fn discover_schema(
        api: &TdhApi,
        rec: &EVENT_RECORD,
        event_id: u16,
        kind: DxgAllocKind,
        is_create: bool,
        ptr_size: u8,
        user_data: &[u8],
    ) -> CachedSchema {
        let mut buf_size: u32 = 0;
        // SAFETY: queries required `TRACE_EVENT_INFO` buffer size for `rec`.
        let rc = unsafe {
            (api.get_event_information)(rec, 0, std::ptr::null(), std::ptr::null_mut(), &mut buf_size)
        };
        if rc != ERROR_INSUFFICIENT_BUFFER
            || buf_size < size_of::<TRACE_EVENT_INFO>() as u32
            || buf_size as usize > MAX_TEI_BYTES
        {
            return CachedSchema::Fallback;
        }
        let words = (buf_size as usize).div_ceil(size_of::<u64>());
        let mut buf = vec![0u64; words];
        let info = buf.as_mut_ptr().cast::<TRACE_EVENT_INFO>();
        // SAFETY: `buf` is 8-byte aligned and holds at least `buf_size` bytes.
        let rc2 = unsafe { (api.get_event_information)(rec, 0, std::ptr::null(), info, &mut buf_size) };
        if rc2 != ERROR_SUCCESS {
            return CachedSchema::Fallback;
        }

        let base = buf.as_ptr().cast::<u8>();
        let total_bytes = (buf_size as usize).min(words * size_of::<u64>());
        // SAFETY: `info` was populated by `TdhGetEventInformation` within `total_bytes`.
        let (top_count, props_ptr) = unsafe {
            let props = std::ptr::addr_of!((*info).EventPropertyInfoArray).cast::<EVENT_PROPERTY_INFO>();
            let array_off = (props as usize).saturating_sub(base as usize);
            let max_fit = total_bytes.saturating_sub(array_off) / size_of::<EVENT_PROPERTY_INFO>();
            let count = ((*info).TopLevelPropertyCount as usize)
                .min((*info).PropertyCount as usize)
                .min(max_fit)
                .min(MAX_TEI_PROPS);
            (count, props)
        };

        let mut running_offset: Option<usize> = Some(0);
        let mut best_handle: Option<DiscoveredField> = None;
        let mut best_size: Option<DiscoveredField> = None;

        for idx in 0..top_count {
            // SAFETY: `idx < top_count <= max_fit`, so `props_ptr.add(idx)` lies inside `buf`.
            let prop = unsafe { *props_ptr.add(idx) };
            let prop_offset = running_offset;
            let (scalar_width, next_offset) = advance_property_offset(&prop, prop_offset, ptr_size);
            running_offset = next_offset;

            if (prop.Flags & (PropertyStruct | PropertyHasCustomSchema)) != 0 {
                continue;
            }
            let Some((name, name_w)) = read_wide_at_offset(base, total_bytes, prop.NameOffset) else {
                continue;
            };
            let width = scalar_width.unwrap_or(ptr_size);

            if let Some(prio) = alloc_handle_field_priority(&name)
                && best_handle.as_ref().is_none_or(|b| prio < b.priority)
            {
                best_handle = Some(DiscoveredField {
                    priority: prio,
                    name_w: name_w.clone(),
                    fixed_offset: prop_offset.filter(|_| scalar_width.is_some()),
                    width,
                });
            }
            if let Some(prio) = alloc_size_field_priority(&name)
                && best_size.as_ref().is_none_or(|b| prio < b.priority)
            {
                best_size = Some(DiscoveredField {
                    priority: prio,
                    name_w,
                    fixed_offset: prop_offset.filter(|_| scalar_width.is_some()),
                    width,
                });
            }
        }

        let Some(handle_field) = best_handle else {
            return CachedSchema::Fallback;
        };
        let handle = resolve_field_access(api, rec, user_data, handle_field);
        let size = match best_size {
            Some(size_field) => Some(resolve_field_access(api, rec, user_data, size_field)),
            None if is_create && event_id != 33 => return CachedSchema::Fallback,
            None => None,
        };
        CachedSchema::Ready { kind, is_create, handle, size }
    }

    fn resolve_field_access(
        api: &TdhApi,
        rec: &EVENT_RECORD,
        user_data: &[u8],
        field: DiscoveredField,
    ) -> FieldAccess {
        if let Some((tdh_val, real_width)) = read_tdh_u64(api, rec, &field.name_w, field.width) {
            if let Some(off) = field.fixed_offset
                && tdh_val != 0
                && read_fixed_uint(user_data, off, real_width) == Some(tdh_val)
            {
                return FieldAccess::Fixed { offset: off, width: real_width };
            }
            return FieldAccess::TdhByName { name_w: field.name_w, width: real_width };
        }
        FieldAccess::TdhByName { name_w: field.name_w, width: field.width }
    }

    fn extract_field(
        api: &TdhApi,
        rec: &EVENT_RECORD,
        user_data: &[u8],
        access: &FieldAccess,
    ) -> Option<u64> {
        match access {
            FieldAccess::Fixed { offset, width } => read_fixed_uint(user_data, *offset, *width),
            FieldAccess::TdhByName { name_w, width } => {
                read_tdh_u64(api, rec, name_w, *width).map(|(val, _)| val)
            }
        }
    }

    fn read_fixed_uint(user_data: &[u8], offset: usize, width: u8) -> Option<u64> {
        let end = offset.checked_add(usize::from(width))?;
        let slice = user_data.get(offset..end)?;
        read_le_uint(slice)
    }

    fn read_tdh_u64(
        api: &TdhApi,
        rec: &EVENT_RECORD,
        name_w: &[u16],
        fallback_width: u8,
    ) -> Option<(u64, u8)> {
        let desc = PROPERTY_DATA_DESCRIPTOR {
            PropertyName: name_w.as_ptr() as u64,
            ArrayIndex: u32::MAX,
            Reserved: 0,
        };
        let width = if let Some(get_size) = api.get_property_size {
            let mut prop_size: u32 = 0;
            // SAFETY: `rec` and `desc` (`name_w`) remain live across the call.
            let rc = unsafe { get_size(rec, 0, std::ptr::null(), 1, &desc, &mut prop_size) };
            if rc == ERROR_SUCCESS && matches!(prop_size, 1 | 2 | 4 | 8) {
                prop_size as u8
            } else {
                fallback_width
            }
        } else {
            fallback_width
        };
        if !matches!(width, 1 | 2 | 4 | 8) {
            return None;
        }
        let mut raw = [0u8; 8];
        // SAFETY: `raw` is 8 bytes >= `width`; `rec` and `desc` (`name_w`) remain live.
        let rc = unsafe {
            (api.get_property)(rec, 0, std::ptr::null(), 1, &desc, u32::from(width), raw.as_mut_ptr())
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let val = read_le_uint(&raw[..usize::from(width)])?;
        Some((val, width))
    }

    fn advance_property_offset(
        prop: &EVENT_PROPERTY_INFO,
        current: Option<usize>,
        ptr_size: u8,
    ) -> (Option<u8>, Option<usize>) {
        let dynamic_flags =
            PropertyStruct | PropertyParamCount | PropertyParamLength | PropertyHasCustomSchema;
        if (prop.Flags & dynamic_flags) != 0 {
            return (None, None);
        }
        // SAFETY: `PropertyStruct` and `PropertyHasCustomSchema` are clear, so `nonStructType` is active;
        // `PropertyParamCount` and `PropertyParamLength` are clear, so `count` and `length` are active.
        let (in_type, count, explicit_len) =
            unsafe { (prop.Anonymous1.nonStructType.InType, prop.Anonymous2.count, prop.Anonymous3.length) };
        let elem_size = fixed_in_type_size(i32::from(in_type), explicit_len, ptr_size);
        let scalar_width =
            elem_size.filter(|&sz| count == 1 && matches!(sz, 1 | 2 | 4 | 8)).map(|sz| sz as u8);
        let next = current.and_then(|off| {
            let sz = elem_size?;
            let total = sz.checked_mul(usize::from(count.max(1)))?;
            off.checked_add(total)
        });
        (scalar_width, next)
    }

    fn fixed_in_type_size(in_type: i32, explicit_len: u16, ptr_size: u8) -> Option<usize> {
        let default_size = match in_type {
            TDH_INTYPE_INT8 | TDH_INTYPE_UINT8 => 1,
            TDH_INTYPE_INT16 | TDH_INTYPE_UINT16 => 2,
            TDH_INTYPE_INT32 | TDH_INTYPE_UINT32 | TDH_INTYPE_HEXINT32 | TDH_INTYPE_BOOLEAN
            | TDH_INTYPE_FLOAT => 4,
            TDH_INTYPE_INT64 | TDH_INTYPE_UINT64 | TDH_INTYPE_HEXINT64 | TDH_INTYPE_DOUBLE
            | TDH_INTYPE_FILETIME => 8,
            TDH_INTYPE_POINTER | TDH_INTYPE_SIZET => usize::from(ptr_size),
            TDH_INTYPE_GUID => 16,
            _ => return None,
        };
        if explicit_len > 0 { Some(usize::from(explicit_len)) } else { Some(default_size) }
    }

    fn read_wide_at_offset(base: *const u8, total_bytes: usize, offset: u32) -> Option<(String, Vec<u16>)> {
        let off = offset as usize;
        if off == 0 || off >= total_bytes {
            return None;
        }
        let avail_u16 = (total_bytes - off) / size_of::<u16>();
        let mut wide_chars = Vec::new();
        for i in 0..avail_u16.min(256) {
            // SAFETY: `off + i * 2 + 1 < total_bytes` inside the `TRACE_EVENT_INFO` buffer.
            let (lo, hi) = unsafe { (*base.add(off + i * 2), *base.add(off + i * 2 + 1)) };
            let code = u16::from_le_bytes([lo, hi]);
            if code == 0 {
                let text = String::from_utf16_lossy(&wide_chars);
                wide_chars.push(0);
                return Some((text, wide_chars));
            }
            wide_chars.push(code);
        }
        None
    }
}

#[cfg(windows)]
pub(crate) use win_impl::decode_dxgkrnl_alloc;
