//! The console's certificate in the service store `vmms\MY`: reading what's there, making the
//! service's own when none fits, and removing the service's own. Which certificate fits, and which
//! of the service's go, is decided in [`crate::console_certificate`].

use super::security::{last_error, wide};
use crate::console_certificate::{FRIENDLY_NAME, Found, Plan, plan, unix_seconds};
use std::ffi::{CStr, c_void};
use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, FILETIME, GetLastError, NTE_BAD_KEYSET, NTE_NOT_FOUND,
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FRIENDLY_NAME_PROP_ID, CERT_KEY_PROV_INFO_PROP_ID, CERT_NAME_ATTR_TYPE,
    CERT_NCRYPT_KEY_SPEC, CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W,
    CERT_SYSTEM_STORE_LOCATION_SHIFT, CERT_SYSTEM_STORE_SERVICES_ID, CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG,
    CRYPT_ACQUIRE_SILENT_FLAG, CRYPT_KEY_PROV_INFO, CTL_USAGE, CertCloseStore,
    CertDeleteCertificateFromStore, CertDuplicateCertificateContext, CertEnumCertificatesInStore,
    CertFreeCertificateContext, CertGetCertificateContextProperty, CertGetEnhancedKeyUsage,
    CertGetNameStringW, CertOpenStore, CryptAcquireCertificatePrivateKey, CryptReleaseContext, HCERTSTORE,
    NCRYPT_KEY_HANDLE, NCRYPT_MACHINE_KEY_FLAG, NCRYPT_PROV_HANDLE, NCRYPT_SILENT_FLAG, NCryptDeleteKey,
    NCryptFreeObject, NCryptOpenKey, NCryptOpenStorageProvider, NCryptSetProperty, szOID_COMMON_NAME,
};
use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsFullyQualified, GetComputerNameExW};
use windows_sys::core::{BOOL, HRESULT, PCWSTR};

mod make;

/// The store Windows looks in for the console's certificate: `MY` of the service `vmms`, which is
/// Hyper-V's management service whether or not that service is there.
const STORE: &str = r"vmms\MY";
/// Where that store is kept: among the services' stores.
const SERVICES: u32 = CERT_SYSTEM_STORE_SERVICES_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT;

/// Two machines starting together make one certificate between them, not one each.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Makes sure the store holds a certificate the console can be served with, and makes the
/// service's own when none fits. Says what it did when it changed the store.
pub fn ensure() -> Result<Option<String>, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let name = computer_name()?;
    let store = Store::open(false)?.ok_or_else(|| format!("The certificate store {STORE} isn't there."))?;
    let (held, found): (Vec<Certificate>, Vec<Found>) = store.certificates().into_iter().unzip();
    let Plan::Make { remove } = plan(&found, &name, now()) else { return Ok(None) };
    make::certificate(&store, &name)?;
    let mut said = format!(
        "No certificate in {STORE} fit this PC's name, {name}, so the service made one for the machines' consoles."
    );
    for (at, certificate) in held.into_iter().enumerate() {
        if remove.contains(&at)
            && let Err(error) = certificate.remove()
        {
            said.push_str(&format!(" An older one of its own couldn't be removed: {error}"));
        }
    }
    Ok(Some(said))
}

/// Removes the service's own certificates for the console, and their keys, as uninstalling does.
/// Says how many there were. A store that isn't there has none.
pub fn forget() -> Result<usize, String> {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(store) = Store::open(true)? else { return Ok(0) };
    let mut removed = 0;
    let mut problems = Vec::new();
    for (certificate, found) in store.certificates() {
        if found.ours {
            match certificate.remove() {
                Ok(()) => removed += 1,
                Err(error) => problems.push(error),
            }
        }
    }
    if problems.is_empty() { Ok(removed) } else { Err(problems.join(" ")) }
}

/// The certificate store, closed when dropped.
struct Store(HCERTSTORE);

impl Store {
    /// Opens the store, making it if it isn't there, or with `existing`, only if it is.
    fn open(existing: bool) -> Result<Option<Store>, String> {
        let name = wide(STORE);
        let flags = SERVICES | if existing { CERT_STORE_OPEN_EXISTING_FLAG } else { 0 };
        // SAFETY: the store's name ends in a zero and outlives the call.
        let store = unsafe { CertOpenStore(CERT_STORE_PROV_SYSTEM_W, 0, 0, flags, name.as_ptr().cast()) };
        if !store.is_null() {
            return Ok(Some(Store(store)));
        }
        // SAFETY: reads this thread's last error, which the call above set.
        let error = unsafe { GetLastError() };
        let missing = [ERROR_FILE_NOT_FOUND, 0x8007_0000 | ERROR_FILE_NOT_FOUND];
        if existing && missing.contains(&error) {
            return Ok(None);
        }
        Err(format!("Opening the certificate store {STORE}: {}", io::Error::from_raw_os_error(error as i32)))
    }

    /// Every certificate in the store, held, with what the choice needs of it.
    fn certificates(&self) -> Vec<(Certificate, Found)> {
        let mut all = Vec::new();
        let mut previous: *const CERT_CONTEXT = null();
        loop {
            // SAFETY: the store is open, and `previous` is null or the last context it gave, which
            // this call frees.
            let context = unsafe { CertEnumCertificatesInStore(self.0, previous) };
            if context.is_null() {
                return all;
            }
            // SAFETY: a context the store just gave; the copy is ours, freed when dropped, so it
            // outlives the walk through the store.
            let certificate = Certificate(unsafe { CertDuplicateCertificateContext(context) });
            let found = certificate.found();
            all.push((certificate, found));
            previous = context;
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: opened by us, and not used after this.
        unsafe { CertCloseStore(self.0, 0) };
    }
}

/// A certificate, freed when dropped.
struct Certificate(*const CERT_CONTEXT);

impl Certificate {
    fn found(&self) -> Found {
        // SAFETY: the context is held, and its certificate's details are part of it.
        let info = unsafe { &*(*self.0).pCertInfo };
        Found {
            subject: self.common_name(),
            usages: self.usages(),
            not_before: unix_seconds(file_time(info.NotBefore)),
            not_after: unix_seconds(file_time(info.NotAfter)),
            ours: self.friendly_name().as_deref() == Some(FRIENDLY_NAME),
            has_key: self.has_key(),
        }
    }

    /// The common name in its subject, or nothing.
    fn common_name(&self) -> String {
        let common_name = szOID_COMMON_NAME.cast::<c_void>();
        // SAFETY: the context is held; asking only for the length.
        let length =
            unsafe { CertGetNameStringW(self.0, CERT_NAME_ATTR_TYPE, 0, common_name, null_mut(), 0) };
        let mut text = vec![0u16; length as usize];
        // SAFETY: as above, with room for `length` characters.
        let written = unsafe {
            CertGetNameStringW(self.0, CERT_NAME_ATTR_TYPE, 0, common_name, text.as_mut_ptr(), length)
        };
        // The length counts the zero at the end.
        text.truncate((written as usize).saturating_sub(1));
        String::from_utf16_lossy(&text)
    }

    /// The enhanced key usages it lists, from its extension and its properties.
    fn usages(&self) -> Vec<String> {
        let mut size = 0u32;
        // SAFETY: the context is held; asking only for the size.
        if unsafe { CertGetEnhancedKeyUsage(self.0, 0, null_mut(), &mut size) } == 0 || size == 0 {
            return Vec::new();
        }
        // u64s, so the CTL_USAGE at its start is aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer has room for `size` bytes.
        if unsafe { CertGetEnhancedKeyUsage(self.0, 0, buffer.as_mut_ptr().cast(), &mut size) } == 0 {
            return Vec::new();
        }
        // SAFETY: Windows wrote a CTL_USAGE at the buffer's start, whose OIDs are in the buffer too.
        let usage = unsafe { &*buffer.as_ptr().cast::<CTL_USAGE>() };
        (0..usage.cUsageIdentifier as usize)
            // SAFETY: each of the `cUsageIdentifier` OIDs is text ending in a zero.
            .map(|at| unsafe { CStr::from_ptr((*usage.rgpszUsageIdentifier.add(at)).cast()) })
            .map(|oid| oid.to_string_lossy().into_owned())
            .collect()
    }

    /// One of its properties, in a buffer aligned for the structure it holds, with its length.
    fn property(&self, id: u32) -> Option<(Vec<u64>, usize)> {
        let mut size = 0u32;
        // SAFETY: the context is held; asking only for the size.
        if unsafe { CertGetCertificateContextProperty(self.0, id, null_mut(), &mut size) } == 0 {
            return None;
        }
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer has room for `size` bytes.
        let read =
            unsafe { CertGetCertificateContextProperty(self.0, id, buffer.as_mut_ptr().cast(), &mut size) };
        (read != 0).then_some((buffer, size as usize))
    }

    fn friendly_name(&self) -> Option<String> {
        let (buffer, size) = self.property(CERT_FRIENDLY_NAME_PROP_ID)?;
        // SAFETY: the property is UTF-16 text, `size` bytes of the buffer.
        let units = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u16>(), size / 2) };
        let end = units.iter().position(|&unit| unit == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }

    /// Whether its private key is there and opens, as the system.
    fn has_key(&self) -> bool {
        let mut key = 0;
        let mut spec = 0;
        let mut ours: BOOL = 0;
        let flags = CRYPT_ACQUIRE_SILENT_FLAG | CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG;
        // SAFETY: the context is held, and the key comes back in places for it.
        if unsafe { CryptAcquireCertificatePrivateKey(self.0, flags, null(), &mut key, &mut spec, &mut ours) }
            == 0
        {
            return false;
        }
        if ours != 0 {
            // SAFETY: a key handle given to us to free, of the kind `spec` says, not used after this.
            unsafe {
                if spec == CERT_NCRYPT_KEY_SPEC {
                    NCryptFreeObject(key);
                } else {
                    CryptReleaseContext(key, 0);
                }
            }
        }
        true
    }

    /// Deletes its key, when it has one that is still there.
    fn delete_key(&self) -> Result<(), String> {
        let Some((buffer, _)) = self.property(CERT_KEY_PROV_INFO_PROP_ID) else { return Ok(()) };
        // SAFETY: Windows wrote a CRYPT_KEY_PROV_INFO at the buffer's start, whose names are in the
        // buffer too.
        let info = unsafe { &*buffer.as_ptr().cast::<CRYPT_KEY_PROV_INFO>() };
        let provider = Provider::open(info.pwszProvName)?;
        let mut handle = 0;
        let flags = (info.dwFlags & NCRYPT_MACHINE_KEY_FLAG) | NCRYPT_SILENT_FLAG;
        // SAFETY: the provider is open, and the key's name ends in a zero.
        let opened =
            unsafe { NCryptOpenKey(provider.0, &mut handle, info.pwszContainerName, info.dwKeySpec, flags) };
        if opened == NTE_BAD_KEYSET || opened == NTE_NOT_FOUND {
            return Ok(());
        }
        checked(opened, "Opening the certificate's key")?;
        Key(handle).delete()
    }

    /// Takes it, and its key, out of the store.
    fn remove(self) -> Result<(), String> {
        let key = self.delete_key();
        let context = self.0;
        std::mem::forget(self);
        // SAFETY: the context is ours; this frees it whether or not it's removed.
        if unsafe { CertDeleteCertificateFromStore(context) } == 0 {
            return Err(last_error(&format!("Removing a certificate from {STORE}")));
        }
        key
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        // SAFETY: ours, and not used after this.
        unsafe { CertFreeCertificateContext(self.0) };
    }
}

/// A key storage provider, closed when dropped.
struct Provider(NCRYPT_PROV_HANDLE);

impl Provider {
    fn open(name: PCWSTR) -> Result<Provider, String> {
        let mut handle = 0;
        // SAFETY: the name ends in a zero, and the handle comes back in a place for it.
        checked(unsafe { NCryptOpenStorageProvider(&mut handle, name, 0) }, "Opening Windows' key storage")?;
        Ok(Provider(handle))
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        // SAFETY: opened by us, and not used after this.
        unsafe { NCryptFreeObject(self.0) };
    }
}

/// A key, closed when dropped.
struct Key(NCRYPT_KEY_HANDLE);

impl Key {
    fn set(&self, property: PCWSTR, value: &[u8], flags: u32, doing: &str) -> Result<(), String> {
        // SAFETY: the key is open, the property's name ends in a zero, and the value is as long as said.
        checked(
            unsafe { NCryptSetProperty(self.0, property, value.as_ptr(), value.len() as u32, flags) },
            doing,
        )
    }

    /// Deletes the key from Windows' key storage.
    fn delete(self) -> Result<(), String> {
        // SAFETY: the key is open; when it's deleted, its handle is freed with it.
        let deleted = unsafe { NCryptDeleteKey(self.0, NCRYPT_SILENT_FLAG) };
        if deleted >= 0 {
            std::mem::forget(self);
        }
        checked(deleted, "Deleting the certificate's key")
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by us, and not used after this.
        unsafe { NCryptFreeObject(self.0) };
    }
}

/// This PC's fully qualified DNS name, as Windows gives it.
fn computer_name() -> Result<String, String> {
    let mut size = 0u32;
    // SAFETY: asking only for the size, with no buffer.
    unsafe { GetComputerNameExW(ComputerNameDnsFullyQualified, null_mut(), &mut size) };
    let mut name = vec![0u16; size as usize];
    // SAFETY: the buffer has room for `size` characters.
    if size == 0
        || unsafe { GetComputerNameExW(ComputerNameDnsFullyQualified, name.as_mut_ptr(), &mut size) } == 0
    {
        return Err(last_error("Reading this PC's name"));
    }
    // Now `size` leaves out the zero at the end.
    name.truncate(size as usize);
    Ok(String::from_utf16_lossy(&name))
}

/// An HRESULT as words when it's a failure.
fn checked(result: HRESULT, doing: &str) -> Result<(), String> {
    if result >= 0 {
        return Ok(());
    }
    Err(format!("{doing}: {} ({result:#010x})", io::Error::from_raw_os_error(result)))
}

fn file_time(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs() as i64)
}
