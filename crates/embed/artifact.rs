use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::process::Command;

pub fn sha256(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64, "a pinned SHA-256 has 64 hex digits");
    std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
}

pub fn verify(path: &Path, expected: [u8; 32]) {
    let mut file = File::open(path).expect("open pinned artifact");
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).expect("hash pinned artifact");
    assert_eq!(
        <[u8; 32]>::from(digest.finalize()),
        expected,
        "artifact checksum mismatch: {}",
        path.display()
    );
}

pub fn fetch(path: &Path, url: &str, expected: [u8; 32]) {
    if !path.exists() {
        fs::create_dir_all(path.parent().expect("artifact parent directory"))
            .expect("create artifact directory");
        let part = path.with_extension(format!("part-{}", std::process::id()));
        let status = Command::new("curl")
            .args([
                "-qfsSL",
                "--retry",
                "2",
                "--connect-timeout",
                "20",
                "--max-time",
                "900",
            ])
            .arg(url)
            .arg("-o")
            .arg(&part)
            .status()
            .expect("run curl to download pinned artifact");
        assert!(status.success(), "pinned artifact download failed: {url}");
        verify(&part, expected);
        fs::rename(part, path).expect("publish verified artifact");
    } else {
        verify(path, expected);
    }
}
