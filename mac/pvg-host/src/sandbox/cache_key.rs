// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! GPU-family and OS-build keyed `MTL4Archive` pipeline cache management.
//!
//! Security model:
//! - Inside Seatbelt, each VM only has write access to its own `<support>/kosm/machines/<vm_id>/`
//!   folder and zero access to `<support>/kosm/shared/` or sibling VMs.
//! - Pre-sandbox, a cold VM (fresh install, clone, or throwaway) seeds its private
//!   `<vm_id>/<cache_key>/kosm-pipelines.mtl4archive` via APFS `clonefile` (or atomic temp-file
//!   rename, mode `0600`) from `<support>/kosm/shared/<cache_key>/kosm-pipelines.mtl4archive`.
//! - Promotion into `<support>/kosm/shared/<cache_key>/` happens strictly outside Seatbelt, checks
//!   `O_NOFOLLOW`, owner UID, and size bounds, validates with `[MTLDevice newArchiveWithURL:]`,
//!   and atomically renames a `0600` temp file into place.

use super::{archive_dir_for_vm, sha256_two};
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Pipeline archive filename inside each GPU-keyed directory.
pub const ARCHIVE_FILENAME: &str = "kosm-pipelines.mtl4archive";
/// Upper bound on a shared seed archive (256 MiB) to bound copy/memory work.
pub const MAX_SHARED_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum length of a validated GPU/OS cache key directory component.
pub const MAX_CACHE_KEY_LEN: usize = 64;
/// macOS `<sys/clonefile.h>` flag refusing to follow symlinks.
const CLONE_NOFOLLOW: u32 = 0x0001;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static DETECTED_KEY: OnceLock<String> = OnceLock::new();

unsafe extern "C" {
    fn fclonefileat(
        srcfd: libc::c_int,
        dst_dirfd: libc::c_int,
        dst: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
    fn pvg_metal_gpu_fingerprint(
        family_out: *mut libc::c_char,
        family_len: usize,
        metal4_out: *mut bool,
        device_out: *mut libc::c_char,
        device_len: usize,
        os_build_out: *mut libc::c_char,
        os_build_len: usize,
    ) -> bool;
    fn pvg_verify_mtl4_archive(archive_path: *const libc::c_char) -> bool;
}

/// Host Metal GPU and OS build identity used to partition `MTL4Archive` files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuCacheFingerprint {
    pub family: String,
    pub metal4: bool,
    pub device_name: String,
    pub os_build: String,
}

impl GpuCacheFingerprint {
    /// Queries the live default Metal GPU and macOS build (`kern.osversion`).
    ///
    /// Must be called strictly AFTER `redirect_metal_shader_cache` in `pvg-host` startup so
    /// `MTLCreateSystemDefaultDevice()` binds to the per-VM shader cache.
    pub fn detect() -> Option<Self> {
        let mut family = [0u8; 64];
        let mut device = [0u8; 128];
        let mut os_build = [0u8; 64];
        let mut metal4 = false;
        // SAFETY: all out-buffers are valid writable byte arrays with matching lengths.
        let ok = unsafe {
            pvg_metal_gpu_fingerprint(
                family.as_mut_ptr().cast(),
                family.len(),
                &raw mut metal4,
                device.as_mut_ptr().cast(),
                device.len(),
                os_build.as_mut_ptr().cast(),
                os_build.len(),
            )
        };
        if !ok {
            return None;
        }
        let read_cstr = |buf: &[u8]| -> String {
            CStr::from_bytes_until_nul(buf)
                .ok()
                .and_then(|s| s.to_str().ok())
                .unwrap_or("unknown")
                .to_owned()
        };
        Some(Self {
            family: read_cstr(&family),
            metal4,
            device_name: read_cstr(&device),
            os_build: read_cstr(&os_build),
        })
    }

    /// Formats a deterministic, traversal-proof cache key:
    /// `<family>[-m4]-<os_build>-<8hex_hash>`.
    pub fn cache_key(&self) -> String {
        let fam = sanitize_segment(&self.family, "metal", 16);
        let os = sanitize_segment(&self.os_build, "os", 16);
        let m4_tag = if self.metal4 { "-m4" } else { "" };

        let mut payload = Vec::with_capacity(self.family.len() + self.device_name.len() + self.os_build.len() + 8);
        payload.extend_from_slice(self.family.as_bytes());
        payload.push(0);
        payload.push(u8::from(self.metal4));
        payload.push(0);
        payload.extend_from_slice(self.device_name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(self.os_build.as_bytes());
        let digest = sha256_two(b"mtl4-cache-key:v1:", &payload);
        let mut hash_hex = String::with_capacity(8);
        for b in &digest[..4] {
            use std::fmt::Write as _;
            let _ = write!(&mut hash_hex, "{b:02x}");
        }

        let key = format!("{fam}{m4_tag}-{os}-{hash_hex}");
        debug_assert!(is_valid_cache_key(&key), "generated invalid cache key: {key}");
        key
    }
}

/// Returns the cached host GPU/OS pipeline cache key, detecting once via Metal.
///
/// Must only be called after `redirect_metal_shader_cache` during `pvg-host` startup.
pub fn current_cache_key() -> String {
    DETECTED_KEY
        .get_or_init(|| {
            GpuCacheFingerprint::detect().map_or_else(
                || {
                    GpuCacheFingerprint {
                        family: "metal".into(),
                        metal4: false,
                        device_name: "fallback".into(),
                        os_build: "unknown".into(),
                    }
                    .cache_key()
                },
                |fp| fp.cache_key(),
            )
        })
        .clone()
}

/// Validates that `key` is a safe GPU/OS cache directory name (`[a-z0-9-]`, at least two `-`
/// delimiters so it never collides with `"metal-cache"`, `"default"`, or path traversal).
pub fn is_valid_cache_key(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_CACHE_KEY_LEN {
        return false;
    }
    if key.starts_with('-') || key.ends_with('-') || key.contains("--") {
        return false;
    }
    let dashes = key.bytes().filter(|&b| b == b'-').count();
    dashes >= 2 && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Returns `<support>/kosm/shared/<cache_key>` if `cache_key` is valid.
pub fn shared_archive_dir(support_dir: &Path, cache_key: &str) -> Option<PathBuf> {
    is_valid_cache_key(cache_key).then(|| support_dir.join("kosm").join("shared").join(cache_key))
}

/// Returns `<support>/kosm/shared/<cache_key>/kosm-pipelines.mtl4archive` if `cache_key` is valid.
pub fn shared_archive_path(support_dir: &Path, cache_key: &str) -> Option<PathBuf> {
    shared_archive_dir(support_dir, cache_key).map(|dir| dir.join(ARCHIVE_FILENAME))
}

/// Returns `<support>/kosm/machines/<vm_id>/<cache_key>` if `cache_key` is valid.
pub fn vm_keyed_archive_dir(support_dir: &Path, vm_id: &str, cache_key: &str) -> Option<PathBuf> {
    is_valid_cache_key(cache_key).then(|| archive_dir_for_vm(support_dir, vm_id).join(cache_key))
}

/// Returns `<support>/kosm/machines/<vm_id>/<cache_key>/kosm-pipelines.mtl4archive`.
pub fn vm_keyed_archive_path(support_dir: &Path, vm_id: &str, cache_key: &str) -> Option<PathBuf> {
    vm_keyed_archive_dir(support_dir, vm_id, cache_key).map(|dir| dir.join(ARCHIVE_FILENAME))
}

/// Validates that `path` is a regular, non-symlink file readable as an `MTL4Archive` on this GPU.
pub fn verify_mtl4_archive(path: &Path) -> bool {
    let Ok((_file, _size)) = open_trusted_regular_file(path) else {
        return false;
    };
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is NUL-terminated for the duration of the call.
    unsafe { pvg_verify_mtl4_archive(cpath.as_ptr()) }
}

/// Outcome of pre-sandbox seeding from the shared GPU-family archive cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedOutcome {
    AlreadyWarm,
    NoSharedSeed,
    Seeded { bytes: u64 },
    Refused(String),
}

/// Pre-sandbox: if `<support>/kosm/machines/<vm_id>/<cache_key>/kosm-pipelines.mtl4archive` does
/// not exist yet and a verified shared seed exists for `cache_key`, atomically clones/copies it
/// into the VM's private directory (`0600`) before Seatbelt confines the process.
pub fn seed_vm_archive_from_shared(support_dir: &Path, vm_id: &str, cache_key: &str) -> SeedOutcome {
    let Some(dst_dir) = vm_keyed_archive_dir(support_dir, vm_id, cache_key) else {
        return SeedOutcome::Refused("invalid cache key".into());
    };
    let Some(shared_path) = shared_archive_path(support_dir, cache_key) else {
        return SeedOutcome::Refused("invalid cache key".into());
    };
    let dst_path = dst_dir.join(ARCHIVE_FILENAME);
    if fs::symlink_metadata(&dst_path).is_ok() {
        return SeedOutcome::AlreadyWarm;
    }
    let (mut src_file, size) = match open_trusted_regular_file(&shared_path) {
        Ok(found) => found,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return SeedOutcome::NoSharedSeed,
        Err(e) => return SeedOutcome::Refused(format!("shared seed unusable: {e}")),
    };
    if let Err(e) = fs::DirBuilder::new().recursive(true).mode(0o700).create(&dst_dir) {
        return SeedOutcome::Refused(format!("cannot create {}: {e}", dst_dir.display()));
    }
    match atomic_stage_file(&mut src_file, &dst_dir, &dst_path, true) {
        Ok(()) => SeedOutcome::Seeded { bytes: size },
        Err(e) => SeedOutcome::Refused(e),
    }
}

/// Atomically promotes a validated VM pipeline archive into `<support>/kosm/shared/<cache_key>/`.
///
/// Must be called outside the Seatbelt sandbox. Refuses symlinks (`O_NOFOLLOW`), foreign-owned
/// files, empty or oversized files, and archives that fail `verify`.
pub fn promote_archive_to_shared(
    src_archive: &Path,
    support_dir: &Path,
    cache_key: &str,
    verify: impl FnOnce(&Path) -> bool,
) -> Result<u64, String> {
    let shared_dir =
        shared_archive_dir(support_dir, cache_key).ok_or_else(|| "invalid cache key".to_owned())?;
    let (mut src_file, size) = open_trusted_regular_file(src_archive)
        .map_err(|e| format!("cannot open source archive {}: {e}", src_archive.display()))?;
    if !verify(src_archive) {
        return Err(format!("archive {} failed Metal 4 verification", src_archive.display()));
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&shared_dir)
        .map_err(|e| format!("cannot create {}: {e}", shared_dir.display()))?;
    let dst_path = shared_dir.join(ARCHIVE_FILENAME);
    // Copy from the already-opened O_NOFOLLOW descriptor (no TOCTOU window) into a 0600 sibling
    // temp file and atomically rename into place.
    atomic_stage_file(&mut src_file, &shared_dir, &dst_path, false)?;
    Ok(size)
}

/// Convenience helper for host promotion of `vm_id`'s active GPU-keyed archive to the shared cache.
pub fn promote_vm_archive_to_shared(support_dir: &Path, vm_id: &str) -> Result<u64, String> {
    let key = current_cache_key();
    let src = vm_keyed_archive_path(support_dir, vm_id, &key)
        .ok_or_else(|| "invalid cache key".to_owned())?;
    promote_archive_to_shared(&src, support_dir, &key, verify_mtl4_archive)
}

/// Removes stale GPU/OS cache key subdirectories under a VM's archive root, keeping `active_key`,
/// `metal-cache`, and any non-cache-key entries untouched.
pub fn prune_stale_cache_keys(vm_dir: &Path, active_key: &str) -> usize {
    let Ok(entries) = fs::read_dir(vm_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == active_key || name_str == "metal-cache" || !is_valid_cache_key(name_str) {
            continue;
        }
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.file_type().is_dir()
            && fs::remove_dir_all(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

fn sanitize_segment(raw: &str, fallback: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .bytes()
        .filter(|b| b.is_ascii_alphanumeric())
        .take(max_len)
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if cleaned.is_empty() { fallback.to_owned() } else { cleaned }
}

fn open_trusted_regular_file(path: &Path) -> io::Result<(File, u64)> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    // SAFETY: `geteuid` is always safe and side-effect free.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "archive owned by another user"));
    }
    let size = meta.len();
    if size == 0 || size > MAX_SHARED_ARCHIVE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("archive size {size} out of bounds"),
        ));
    }
    Ok((file, size))
}

fn atomic_stage_file(
    src_file: &mut File,
    dst_dir: &Path,
    dst_path: &Path,
    allow_clonefile: bool,
) -> Result<(), String> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dst_dir.join(format!(".archive.{}.{seq}.tmp", std::process::id()));

    let mut cloned = false;
    if allow_clonefile
        && let Ok(c_tmp) = CString::new(tmp_path.as_os_str().as_bytes())
    {
        // SAFETY: `src_file` is an open, O_NOFOLLOW-verified regular file descriptor and `c_tmp`
        // is NUL-terminated. `fclonefileat` with `CLONE_NOFOLLOW` eliminates path TOCTOU.
        if unsafe { fclonefileat(src_file.as_raw_fd(), libc::AT_FDCWD, c_tmp.as_ptr(), CLONE_NOFOLLOW) } == 0
        {
            let _ = unsafe { libc::chmod(c_tmp.as_ptr(), 0o600) };
            cloned = true;
        }
    }

    if !cloned {
        let write_res = (|| -> io::Result<()> {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp_path)?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = src_file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
            }
            out.sync_all()
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("cannot stage archive {}: {e}", tmp_path.display()));
        }
    }

    if let Err(e) = fs::rename(&tmp_path, dst_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("cannot rename staged archive to {}: {e}", dst_path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Scratch {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("pvg-cache-key-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn gpu_cache_key_partitions_family_metal4_device_and_os_build() {
        let m5 = GpuCacheFingerprint {
            family: "apple10".into(),
            metal4: true,
            device_name: "Apple M5 Ultra".into(),
            os_build: "27D12".into(),
        };
        let m5_new_os = GpuCacheFingerprint { os_build: "27E01".into(), ..m5.clone() };
        let m4 = GpuCacheFingerprint {
            family: "apple9".into(),
            metal4: true,
            device_name: "Apple M4 Max".into(),
            os_build: "27D12".into(),
        };
        let no_m4 = GpuCacheFingerprint { metal4: false, ..m5.clone() };

        let k_m5 = m5.cache_key();
        let k_m5_new = m5_new_os.cache_key();
        let k_m4 = m4.cache_key();
        let k_no_m4 = no_m4.cache_key();

        assert!(k_m5.starts_with("apple10-m4-27d12-"), "{k_m5}");
        assert!(k_m4.starts_with("apple9-m4-27d12-"), "{k_m4}");
        assert!(k_no_m4.starts_with("apple10-27d12-"), "{k_no_m4}");
        assert_eq!(k_m5, m5.cache_key(), "cache key must be deterministic");
        assert_ne!(k_m5, k_m5_new);
        assert_ne!(k_m5, k_m4);
        assert_ne!(k_m5, k_no_m4);
        for key in [&k_m5, &k_m5_new, &k_m4, &k_no_m4] {
            assert!(is_valid_cache_key(key), "invalid key {key}");
        }
    }

    #[test]
    fn cache_key_validator_rejects_traversal_and_reserved_names() {
        for bad in ["", ".", "..", "../etc", "metal-cache", "default", "a-b", "Apple10-m4-27d12-abcd", "a--b-c"] {
            assert!(!is_valid_cache_key(bad), "must reject {bad:?}");
        }
        assert!(is_valid_cache_key("apple10-m4-27d12-0123abcd"));
    }

    #[test]
    fn promote_and_seed_round_trip_atomic_permissions_and_refuse_symlinks() {
        let root = scratch("roundtrip");
        let support = root.0.join("support");
        let key = "apple10-m4-27d12-deadbeef";

        // Cold VM with no shared archive reports NoSharedSeed.
        assert_eq!(seed_vm_archive_from_shared(&support, "vm-b", key), SeedOutcome::NoSharedSeed);

        // Create VM A's archive and promote it atomically.
        let vm_a_dir = vm_keyed_archive_dir(&support, "vm-a", key).unwrap();
        fs::create_dir_all(&vm_a_dir).unwrap();
        let vm_a_archive = vm_a_dir.join(ARCHIVE_FILENAME);
        fs::write(&vm_a_archive, b"fake-mtl4-pipeline-binary-payload").unwrap();

        // Failing verifier refuses promotion and creates no shared archive.
        assert!(promote_archive_to_shared(&vm_a_archive, &support, key, |_| false).is_err());
        assert!(!shared_archive_path(&support, key).unwrap().exists());

        // Passing verifier promotes atomically with mode 0600 and zero leftover temp files.
        let promoted = promote_archive_to_shared(&vm_a_archive, &support, key, |_| true).unwrap();
        assert_eq!(promoted, b"fake-mtl4-pipeline-binary-payload".len() as u64);
        let shared = shared_archive_path(&support, key).unwrap();
        assert_eq!(fs::read(&shared).unwrap(), b"fake-mtl4-pipeline-binary-payload");
        assert_eq!(fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o600);

        // Cold VM B seeds from shared cache into its own isolated directory.
        assert_eq!(
            seed_vm_archive_from_shared(&support, "vm-b", key),
            SeedOutcome::Seeded { bytes: promoted }
        );
        let vm_b_archive = vm_keyed_archive_path(&support, "vm-b", key).unwrap();
        assert_eq!(fs::read(&vm_b_archive).unwrap(), b"fake-mtl4-pipeline-binary-payload");
        assert_eq!(fs::metadata(&vm_b_archive).unwrap().permissions().mode() & 0o777, 0o600);

        // Second seed on VM B sees it is already warm and does not overwrite VM B's updates.
        fs::write(&vm_b_archive, b"vm-b-custom-pipelines").unwrap();
        assert_eq!(seed_vm_archive_from_shared(&support, "vm-b", key), SeedOutcome::AlreadyWarm);
        assert_eq!(fs::read(&vm_b_archive).unwrap(), b"vm-b-custom-pipelines");
        assert_eq!(fs::read(&shared).unwrap(), b"fake-mtl4-pipeline-binary-payload");

        // Symlink as source or shared seed must be refused via O_NOFOLLOW.
        let link_src = root.0.join("evil-link.mtl4archive");
        std::os::unix::fs::symlink(&vm_a_archive, &link_src).unwrap();
        assert!(promote_archive_to_shared(&link_src, &support, key, |_| true).is_err());

        let symlink_key = "apple10-m4-27d12-11112222";
        let shared_sym_dir = shared_archive_dir(&support, symlink_key).unwrap();
        fs::create_dir_all(&shared_sym_dir).unwrap();
        std::os::unix::fs::symlink(&vm_a_archive, shared_sym_dir.join(ARCHIVE_FILENAME)).unwrap();
        assert!(matches!(
            seed_vm_archive_from_shared(&support, "vm-c", symlink_key),
            SeedOutcome::Refused(_)
        ));
    }

    #[test]
    fn prune_stale_cache_keys_preserves_active_and_metal_cache() {
        let root = scratch("prune");
        let vm_dir = root.0.join("vm-a");
        let active = "apple10-m4-27d12-11111111";
        let old1 = "apple10-m4-27c01-22222222";
        let old2 = "apple9-m4-26a10-33333333";
        fs::create_dir_all(vm_dir.join(active)).unwrap();
        fs::create_dir_all(vm_dir.join(old1)).unwrap();
        fs::create_dir_all(vm_dir.join(old2)).unwrap();
        fs::create_dir_all(vm_dir.join("metal-cache")).unwrap();
        fs::create_dir_all(vm_dir.join("notes")).unwrap();

        let removed = prune_stale_cache_keys(&vm_dir, active);
        assert_eq!(removed, 2);
        assert!(vm_dir.join(active).is_dir());
        assert!(vm_dir.join("metal-cache").is_dir());
        assert!(vm_dir.join("notes").is_dir());
        assert!(!vm_dir.join(old1).exists());
        assert!(!vm_dir.join(old2).exists());
    }

    #[test]
    fn live_metal_gpu_fingerprint_produces_valid_key() {
        let fp = GpuCacheFingerprint::detect().expect("macOS host should have a Metal GPU");
        let key = fp.cache_key();
        assert!(is_valid_cache_key(&key), "unexpected live cache key: {key} (fp={fp:?})");
        assert!(!fp.device_name.is_empty());
        assert!(!fp.os_build.is_empty());
    }
}
