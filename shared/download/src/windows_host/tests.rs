use super::*;

#[test]
fn a_partial_file_and_a_mark_replace_the_last_extension() {
    let file = Path::new(r"C:\cache\debian\debian-13.8.0-amd64-netinst.iso");
    assert_eq!(partial_file(file), Path::new(r"C:\cache\debian\debian-13.8.0-amd64-netinst.part"));
    assert_eq!(checked_marker(file), Path::new(r"C:\cache\debian\debian-13.8.0-amd64-netinst.sha256"));
}

#[test]
fn a_mark_is_read_exactly() {
    assert!(marker_says("abc\r\n", "abc"));
    assert!(!marker_says("ABC", "abc"));
    assert!(!marker_says("", "abc"));
}

#[test]
fn curl_follows_only_https_and_is_held_to_a_size_for_small_files() {
    let small = small_words("https://example.org/SHA256SUMS");
    let joined = small.join(" ");
    assert!(joined.contains("--proto =https --proto-redir =https"));
    assert!(joined.contains("--speed-limit 1 --speed-time 60"));
    assert!(joined.ends_with(&format!("--max-filesize {SMALL_LIMIT} https://example.org/SHA256SUMS")));
    let head = head_words("https://example.org/a.iso");
    assert_eq!(head[head.len() - 2..], ["--head", "https://example.org/a.iso"]);
    let download = download_words("https://example.org/a.iso", Path::new(r"C:\c\a.part"));
    assert_eq!(
        download[download.len() - 5..],
        ["--continue-at", "-", "--output", r"C:\c\a.part", "https://example.org/a.iso"]
    );
}

#[test]
fn the_last_length_after_redirects_is_the_file_s() {
    let headers = b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: x\r\n\r\n\
                    HTTP/2 200\r\ncontent-length: 832569344\r\n\r\n";
    assert_eq!(content_length(headers), Some(832_569_344));
    assert_eq!(content_length(b"HTTP/2 200\r\n\r\n"), None);
}

#[test]
fn each_installer_is_named_as_a_person_knows_it() {
    assert_eq!(label("ubuntu-26.04.1-live-server-amd64.iso"), "Ubuntu 26.04.1");
    assert_eq!(label("debian-13.8.0-amd64-netinst.iso"), "Debian 13.8.0");
    assert_eq!(label("Fedora-Server-dvd-x86_64-45-1.4.iso"), "Fedora Server 45");
    assert_eq!(label("archlinux-2026.12.01-x86_64.iso"), "Arch Linux 2026.12.01");
    assert_eq!(label("other.iso"), "other.iso");
}

#[test]
fn progress_is_said_in_megabytes_and_stepped_by_the_percent() {
    let mb = 1 << 20;
    assert_eq!(
        progress("Debian 13.8.0", 312 * mb + 5, Some(794 * mb)),
        "Downloading Debian 13.8.0: 312 of 794 MB"
    );
    assert_eq!(progress("Debian 13.8.0", 3 * mb, None), "Downloading Debian 13.8.0: 3 MB");
    assert_eq!(step(0, Some(200)), 0);
    assert_eq!(step(199, Some(200)), 99);
    assert_eq!(step(300, Some(200)), 100);
    assert_eq!(step(5, Some(0)), 100);
    assert_eq!(step(15 * mb, None), 0);
    assert_eq!(step(16 * mb, None), 1);
}
