//! Making the service's own certificate for the console: a new key in Windows' key storage that
//! the machines may read, and a certificate signed by it, made out to this PC's name, for a
//! server.

use super::super::security::{ADMINISTRATORS, Descriptor, SYSTEM, VIRTUAL_MACHINES, last_error, wide};
use super::{Certificate, Key, Provider, STORE, Store, checked};
use crate::console_certificate::{FRIENDLY_NAME, SERVER_AUTHENTICATION, YEARS, years_later};
use std::ffi::{CString, c_void};
use std::ptr::{null, null_mut};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_RSA_ALGORITHM, CERT_ALT_NAME_ENTRY, CERT_ALT_NAME_ENTRY_0, CERT_ALT_NAME_INFO, CERT_EXTENSION,
    CERT_EXTENSIONS, CERT_FRIENDLY_NAME_PROP_ID, CERT_STORE_ADD_NEW, CERT_X500_NAME_STR,
    CRYPT_ALGORITHM_IDENTIFIER, CRYPT_INTEGER_BLOB, CRYPT_KEY_PROV_INFO, CTL_USAGE,
    CertAddCertificateContextToStore, CertCreateSelfSignCertificate, CertSetCertificateContextProperty,
    CertStrToNameW, CryptEncodeObjectEx, MS_KEY_STORAGE_PROVIDER, NCRYPT_EXPORT_POLICY_PROPERTY,
    NCRYPT_LENGTH_PROPERTY, NCRYPT_MACHINE_KEY_FLAG, NCRYPT_PERSIST_FLAG, NCRYPT_SECURITY_DESCR_PROPERTY,
    NCRYPT_SILENT_FLAG, NCryptCreatePersistedKey, NCryptFinalizeKey, X509_ALTERNATE_NAME, X509_ASN_ENCODING,
    X509_ENHANCED_KEY_USAGE, szOID_ENHANCED_KEY_USAGE, szOID_RSA_SHA256RSA, szOID_SUBJECT_ALT_NAME2,
};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetSecurityDescriptorLength};
use windows_sys::Win32::System::SystemInformation::GetSystemTime;
use windows_sys::core::PCSTR;

/// The size of the key, in bits.
const KEY_BITS: u32 = 2048;
/// That the key can't be exported: no export policy flags at all.
const NOT_EXPORTABLE: u32 = 0;
/// A DNS name, as a subject alternative name's kind.
const DNS_NAME: u32 = 3;

/// Makes the service's own certificate for the PC named `name`, with a new key, and adds it to the
/// store.
pub(super) fn certificate(store: &Store, name: &str) -> Result<(), String> {
    let provider = Provider::open(MS_KEY_STORAGE_PROVIDER)?;
    let key_name = wide(format!("{FRIENDLY_NAME} {}", unique()));
    let mut handle = 0;
    // SAFETY: the provider is open, the names end in a zero, and the key comes back in a place for it.
    let made = unsafe {
        NCryptCreatePersistedKey(
            provider.0,
            &mut handle,
            BCRYPT_RSA_ALGORITHM,
            key_name.as_ptr(),
            0,
            NCRYPT_MACHINE_KEY_FLAG,
        )
    };
    checked(made, "Making the key for the console's certificate")?;
    let key = Key(handle);
    key.set(NCRYPT_LENGTH_PROPERTY, &KEY_BITS.to_le_bytes(), 0, "Setting the key's size")?;
    key.set(
        NCRYPT_EXPORT_POLICY_PROPERTY,
        &NOT_EXPORTABLE.to_le_bytes(),
        0,
        "Making the key not exportable",
    )?;
    // SAFETY: the key is open and set up.
    checked(unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) }, "Making the key")?;
    // The key is kept by Windows from here, so it goes again if the certificate isn't made.
    let certified = readable_by_machines(&key).and_then(|()| certify(store, name, &key, &key_name));
    if certified.is_err() {
        let _ = key.delete();
    }
    certified
}

/// Lets every machine's worker process read the key, as it serves the console with it. The system
/// and administrators keep full control, so the service, and the uninstaller, can delete it.
fn readable_by_machines(key: &Key) -> Result<(), String> {
    let sddl = format!("D:P(A;;FA;;;{SYSTEM})(A;;FA;;;{ADMINISTRATORS})(A;;FR;;;{VIRTUAL_MACHINES})");
    let descriptor = Descriptor::new(&sddl)?;
    // SAFETY: a valid descriptor, made just now.
    let length = unsafe { GetSecurityDescriptorLength(descriptor.as_ptr()) } as usize;
    // SAFETY: the descriptor is `length` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(descriptor.as_ptr().cast::<u8>(), length) };
    key.set(
        NCRYPT_SECURITY_DESCR_PROPERTY,
        bytes,
        // Only the DACL changes, and it's written to the key where Windows keeps it.
        DACL_SECURITY_INFORMATION | NCRYPT_PERSIST_FLAG,
        "Letting the machines read the console certificate's key",
    )
}

/// Makes the certificate itself, signed by its own key, and adds it to the store.
fn certify(store: &Store, name: &str, key: &Key, key_name: &[u16]) -> Result<(), String> {
    let mut subject = encoded_name(&format!("CN=\"{name}\""))?;
    let subject = CRYPT_INTEGER_BLOB { cbData: subject.len() as u32, pbData: subject.as_mut_ptr() };

    let server = CString::new(SERVER_AUTHENTICATION).expect("an OID has no zero in it");
    let mut usages = [server.as_ptr().cast_mut().cast::<u8>()];
    let usage = CTL_USAGE { cUsageIdentifier: 1, rgpszUsageIdentifier: usages.as_mut_ptr() };
    let mut usage = encoded(X509_ENHANCED_KEY_USAGE, (&raw const usage).cast())?;
    let mut dns_name = wide(name);
    let mut entries = [CERT_ALT_NAME_ENTRY {
        dwAltNameChoice: DNS_NAME,
        Anonymous: CERT_ALT_NAME_ENTRY_0 { pwszDNSName: dns_name.as_mut_ptr() },
    }];
    let names = CERT_ALT_NAME_INFO { cAltEntry: 1, rgAltEntry: entries.as_mut_ptr() };
    let mut names = encoded(X509_ALTERNATE_NAME, (&raw const names).cast())?;
    let mut extensions =
        [extension(szOID_ENHANCED_KEY_USAGE, &mut usage), extension(szOID_SUBJECT_ALT_NAME2, &mut names)];
    let extensions =
        CERT_EXTENSIONS { cExtension: extensions.len() as u32, rgExtension: extensions.as_mut_ptr() };

    // Where the key is kept, so the certificate in the store leads to it.
    let mut container = key_name.to_vec();
    let kept = CRYPT_KEY_PROV_INFO {
        pwszContainerName: container.as_mut_ptr(),
        pwszProvName: MS_KEY_STORAGE_PROVIDER.cast_mut(),
        dwProvType: 0,
        dwFlags: NCRYPT_MACHINE_KEY_FLAG,
        cProvParam: 0,
        rgProvParam: null_mut(),
        dwKeySpec: 0,
    };
    let signature = CRYPT_ALGORITHM_IDENTIFIER {
        pszObjId: szOID_RSA_SHA256RSA.cast_mut(),
        Parameters: Default::default(),
    };
    let mut start = SYSTEMTIME::default();
    // SAFETY: a place for the time.
    unsafe { GetSystemTime(&mut start) };
    let (year, month, day) = years_later(start.wYear, start.wMonth, start.wDay, YEARS);
    let end = SYSTEMTIME { wYear: year, wMonth: month, wDay: day, ..start };

    // SAFETY: the key is open, and everything pointed at lives until the call returns; the
    // certificate comes back ours to free.
    let context = unsafe {
        CertCreateSelfSignCertificate(key.0, &subject, 0, &kept, &signature, &start, &end, &extensions)
    };
    if context.is_null() {
        return Err(last_error("Making the console's certificate"));
    }
    let certificate = Certificate(context);
    let friendly = wide(FRIENDLY_NAME);
    let friendly = CRYPT_INTEGER_BLOB {
        cbData: (friendly.len() * size_of::<u16>()) as u32,
        pbData: friendly.as_ptr().cast_mut().cast(),
    };
    // SAFETY: the certificate is held, and the name is text ending in a zero, as long as said.
    let named = unsafe {
        CertSetCertificateContextProperty(
            certificate.0,
            CERT_FRIENDLY_NAME_PROP_ID,
            0,
            (&raw const friendly).cast(),
        )
    };
    if named == 0 {
        return Err(last_error("Naming the console's certificate"));
    }
    // SAFETY: the store is open and the certificate held; no copy of it is asked for back.
    if unsafe { CertAddCertificateContextToStore(store.0, certificate.0, CERT_STORE_ADD_NEW, null_mut()) }
        == 0
    {
        return Err(last_error(&format!("Adding the console's certificate to {STORE}")));
    }
    Ok(())
}

/// An X.500 name, such as `CN=desk`, as a certificate holds it.
fn encoded_name(x500: &str) -> Result<Vec<u8>, String> {
    let text = wide(x500);
    let mut size = 0u32;
    let doing = format!("Writing the name {x500}");
    // SAFETY: the text ends in a zero; asking only for the size.
    let sized = unsafe {
        CertStrToNameW(
            X509_ASN_ENCODING,
            text.as_ptr(),
            CERT_X500_NAME_STR,
            null(),
            null_mut(),
            &mut size,
            null_mut(),
        )
    };
    if sized == 0 {
        return Err(last_error(&doing));
    }
    let mut encoded = vec![0u8; size as usize];
    // SAFETY: as above, with room for `size` bytes.
    let written = unsafe {
        CertStrToNameW(
            X509_ASN_ENCODING,
            text.as_ptr(),
            CERT_X500_NAME_STR,
            null(),
            encoded.as_mut_ptr(),
            &mut size,
            null_mut(),
        )
    };
    if written == 0 {
        return Err(last_error(&doing));
    }
    encoded.truncate(size as usize);
    Ok(encoded)
}

/// A certificate's part, of the kind `kind` names, as a certificate holds it.
fn encoded(kind: PCSTR, part: *const c_void) -> Result<Vec<u8>, String> {
    let mut size = 0u32;
    // SAFETY: the caller gives a structure of the kind named; asking only for the size.
    if unsafe { CryptEncodeObjectEx(X509_ASN_ENCODING, kind, part, 0, null(), null_mut(), &mut size) } == 0 {
        return Err(last_error("Writing the console certificate's extensions"));
    }
    let mut encoded = vec![0u8; size as usize];
    // SAFETY: as above, with room for `size` bytes.
    let written = unsafe {
        CryptEncodeObjectEx(X509_ASN_ENCODING, kind, part, 0, null(), encoded.as_mut_ptr().cast(), &mut size)
    };
    if written == 0 {
        return Err(last_error("Writing the console certificate's extensions"));
    }
    encoded.truncate(size as usize);
    Ok(encoded)
}

/// An extension that isn't critical, pointing at its encoded value.
fn extension(oid: PCSTR, value: &mut [u8]) -> CERT_EXTENSION {
    CERT_EXTENSION {
        pszObjId: oid.cast_mut(),
        fCritical: 0,
        Value: CRYPT_INTEGER_BLOB { cbData: value.len() as u32, pbData: value.as_mut_ptr() },
    }
}

/// A number no earlier key's name has, for the new key's.
fn unique() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_nanos())
}
