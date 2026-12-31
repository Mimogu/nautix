use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiHash {
    pub md5: String,
    pub sha1: String,
    pub sha256: String,
    pub sha512: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyEntry {
    pub filename: String,
    pub expected: String,
    pub actual: Option<String>,
    pub ok: bool,
    pub error: Option<String>,
}

/// Returns `true` for standard SHA-256 checksum manifest filenames.
pub fn is_checksum_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".sha256")
        || lower.ends_with(".sha256sum")
        || lower == "sha256sums"
        || lower == "sha256sums.txt"
}

fn open_regular_file(path: &Path) -> Result<File, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Cannot inspect {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Refusing to hash non-regular file: {}", path.display()));
    }
    File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))
}

/// Computes MD5, SHA-1, SHA-256, and SHA-512 in a single buffered streaming pass.
pub fn compute_all_hashes(path: &Path) -> Result<MultiHash, String> {
    let mut file = open_regular_file(path)?;
    let mut md5_ctx = md5::Context::new();
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut sha512 = Sha512::new();

    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Read error on {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        md5_ctx.consume(chunk);
        sha1.update(chunk);
        sha256.update(chunk);
        sha512.update(chunk);
    }

    Ok(MultiHash {
        md5: format!("{:x}", md5_ctx.finalize()),
        sha1: sha1.finalize_hex(),
        sha256: sha256.finalize_hex(),
        sha512: sha512.finalize_hex(),
    })
}

/// Computes the lowercase hex SHA-256 digest of an in-memory byte slice.
pub fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize_hex()
}

/// Computes the lowercase hex SHA-256 digest of a file using streaming I/O.
pub fn sha256_file_io(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut sha256 = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        sha256.update(&buf[..n]);
    }
    Ok(sha256.finalize_hex())
}

fn compute_sha256_only(path: &Path) -> Result<String, String> {
    let mut file = open_regular_file(path)?;
    let mut sha256 = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("Read error on {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        sha256.update(&buf[..n]);
    }
    Ok(sha256.finalize_hex())
}

/// Writes GNU-compatible `<hex>  <filename>\n` lines for all regular files in `paths`.
pub fn write_sha256sum_file(paths: &[PathBuf], dest_file: &Path) -> Result<usize, String> {
    let mut lines = Vec::new();
    for p in paths {
        let Ok(meta) = fs::metadata(p) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.contains('\n') || name.contains('\r') {
            return Err(format!(
                "Cannot write checksum entry for filename containing newline: {name:?}"
            ));
        }
        let hash = compute_sha256_only(p)?;
        lines.push(format!("{hash}  {name}\n"));
    }
    if lines.is_empty() {
        return Err("No regular files selected to hash".to_owned());
    }
    let body = lines.concat();
    crate::fs_ops::atomic_write_file(dest_file, body.as_bytes())
        .map_err(|e| format!("Cannot write {}: {e}", dest_file.display()))?;
    Ok(lines.len())
}

fn resolve_manifest_base_dir(sum_file: &Path) -> Result<(&Path, PathBuf), String> {
    let raw_parent = sum_file
        .parent()
        .ok_or_else(|| "Checksum file has no parent directory".to_owned())?;
    let base_dir = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };
    let canon_base = fs::canonicalize(base_dir).map_err(|e| {
        format!(
            "Cannot resolve checksum directory {}: {e}",
            base_dir.display()
        )
    })?;
    Ok((base_dir, canon_base))
}

/// Parses and verifies a GNU `sha256sum` manifest, safely rejecting any path traversal (`..` or
/// absolute paths) outside `sum_file.parent()`.
pub fn verify_sha256sum_file(sum_file: &Path) -> Result<Vec<VerifyEntry>, String> {
    let (base_dir, canon_base) = resolve_manifest_base_dir(sum_file)?;
    let manifest_meta = fs::metadata(sum_file)
        .map_err(|e| format!("Cannot inspect {}: {e}", sum_file.display()))?;
    if !manifest_meta.is_file() {
        return Err(format!(
            "Checksum manifest is not a regular file: {}",
            sum_file.display()
        ));
    }
    if manifest_meta.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "Checksum manifest exceeds {} MiB limit",
            MAX_MANIFEST_BYTES / (1024 * 1024)
        ));
    }
    let file = File::open(sum_file)
        .map_err(|e| format!("Cannot read {}: {e}", sum_file.display()))?;
    let mut raw_bytes = Vec::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .map_err(|e| format!("Cannot read {}: {e}", sum_file.display()))?;
    if raw_bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "Checksum manifest exceeds {} MiB limit",
            MAX_MANIFEST_BYTES / (1024 * 1024)
        ));
    }
    let text = String::from_utf8(raw_bytes)
        .map_err(|e| format!("Checksum manifest {} is not valid UTF-8: {e}", sum_file.display()))?;

    let mut results = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((expected, filename)) = parse_sha256_line(line) else {
            continue;
        };

        if !is_safe_relative_path(Path::new(&filename)) {
            results.push(VerifyEntry {
                filename,
                expected,
                actual: None,
                ok: false,
                error: Some("Rejected unsafe path outside checksum directory".to_owned()),
            });
            continue;
        }

        let target = base_dir.join(&filename);
        match fs::canonicalize(&target) {
            Ok(canon_target) => {
                if !canon_target.starts_with(&canon_base) {
                    results.push(VerifyEntry {
                        filename,
                        expected,
                        actual: None,
                        ok: false,
                        error: Some("Rejected symlink escaping checksum directory".to_owned()),
                    });
                    continue;
                }
                match compute_sha256_only(&canon_target) {
                    Ok(actual) => {
                        let ok = actual.eq_ignore_ascii_case(&expected);
                        results.push(VerifyEntry {
                            filename,
                            expected,
                            actual: Some(actual),
                            ok,
                            error: if ok {
                                None
                            } else {
                                Some("Checksum mismatch".to_owned())
                            },
                        });
                    }
                    Err(e) => {
                        results.push(VerifyEntry {
                            filename,
                            expected,
                            actual: None,
                            ok: false,
                            error: Some(e),
                        });
                    }
                }
            }
            Err(e) => {
                results.push(VerifyEntry {
                    filename,
                    expected,
                    actual: None,
                    ok: false,
                    error: Some(format!("File not found: {e}")),
                });
            }
        }
    }

    Ok(results)
}

fn parse_sha256_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let hex = parts.next()?.trim();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let rest = parts.next()?.trim_start();
    let filename = rest.strip_prefix('*').unwrap_or(rest).trim();
    if filename.is_empty() {
        return None;
    }
    Some((hex.to_ascii_lowercase(), filename.to_owned()))
}

fn is_safe_relative_path(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

// ---------------------------------------------------------------------------
// Pure-Rust FIPS 180-4 Streaming Hashers (SHA-1, SHA-256, SHA-512)
// ---------------------------------------------------------------------------

struct Sha1 {
    h: [u32; 5],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha1 {
    fn new() -> Self {
        Self {
            h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(40);
        for word in self.h {
            hex.push_str(&format!("{word:08x}"));
        }
        hex
    }
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(64);
        for word in self.h {
            hex.push_str(&format!("{word:08x}"));
        }
        hex
    }
}

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

struct Sha512 {
    h: [u64; 8],
    buf: [u8; 128],
    buf_len: usize,
    total_bytes: u128,
}

impl Sha512 {
    fn new() -> Self {
        Self {
            h: [
                0x6a09e667f3bcc908,
                0xbb67ae8584caa73b,
                0x3c6ef372fe94f82b,
                0xa54ff53a5f1d36f1,
                0x510e527fade682d1,
                0x9b05688c2b3e6c1f,
                0x1f83d9abfb41bd6b,
                0x5be0cd19137e2179,
            ],
            buf: [0u8; 128],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u128);
        if self.buf_len > 0 {
            let need = 128 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 128 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 128 {
            let mut block = [0u8; 128];
            block.copy_from_slice(&data[..128]);
            self.compress(&block);
            data = &data[128..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 128]) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            w[i] = u64::from_be_bytes([
                block[8 * i],
                block[8 * i + 1],
                block[8 * i + 2],
                block[8 * i + 3],
                block[8 * i + 4],
                block[8 * i + 5],
                block[8 * i + 6],
                block[8 * i + 7],
            ]);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA512_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
        self.h[5] = self.h[5].wrapping_add(f);
        self.h[6] = self.h[6].wrapping_add(g);
        self.h[7] = self.h[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 112 {
            self.buf[self.buf_len..128].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..112].fill(0);
        self.buf[112..128].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut hex = String::with_capacity(128);
        for word in self.h {
            hex.push_str(&format!("{word:016x}"));
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-checksum-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn matches_official_nist_and_rfc_test_vectors() {
        let dir = unique_temp_dir("vectors");

        let empty_path = dir.join("empty.bin");
        fs::write(&empty_path, b"").unwrap();
        let h_empty = compute_all_hashes(&empty_path).unwrap();
        assert_eq!(h_empty.md5, "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(h_empty.sha1, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            h_empty.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            h_empty.sha512,
            "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
             47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
        );

        let abc_path = dir.join("abc.txt");
        fs::write(&abc_path, b"abc").unwrap();
        let h_abc = compute_all_hashes(&abc_path).unwrap();
        assert_eq!(h_abc.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(h_abc.sha1, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            h_abc.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            h_abc.sha512,
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
             2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn checksum_file_detection_and_write_verify_roundtrip() {
        assert!(is_checksum_file(Path::new("/tmp/release.sha256")));
        assert!(is_checksum_file(Path::new("/tmp/files.sha256sum")));
        assert!(is_checksum_file(Path::new("/tmp/SHA256SUMS")));
        assert!(is_checksum_file(Path::new("/tmp/sha256sums.txt")));
        assert!(!is_checksum_file(Path::new("/tmp/readme.md")));

        let dir = unique_temp_dir("roundtrip");
        let f1 = dir.join("alpha.txt");
        let f2 = dir.join("beta.txt");
        fs::write(&f1, "hello alpha").unwrap();
        fs::write(&f2, "hello beta").unwrap();

        let sum_file = dir.join("SHA256SUMS");
        let count = write_sha256sum_file(&[f1.clone(), f2.clone()], &sum_file).unwrap();
        assert_eq!(count, 2);

        // Clean verification: both OK.
        let entries = verify_sha256sum_file(&sum_file).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.ok && e.error.is_none()));

        // Tamper with beta.txt and inject a path traversal entry into SHA256SUMS.
        fs::write(&f2, "tampered beta").unwrap();
        let mut manifest = fs::read_to_string(&sum_file).unwrap();
        manifest.push_str(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855  ../escape.txt\n",
        );
        fs::write(&sum_file, manifest).unwrap();

        let after = verify_sha256sum_file(&sum_file).unwrap();
        assert_eq!(after.len(), 3);
        assert!(after[0].ok);
        assert!(!after[1].ok);
        assert!(after[1].error.as_deref().unwrap().contains("mismatch"));
        assert!(!after[2].ok);
        assert!(after[2].error.as_deref().unwrap().contains("unsafe path"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_manifest_resolves_dot_and_blocks_symlink_escape_fifo_and_newlines() {
        // Bare relative filename has empty parent "" which must normalize to "." and canonicalize!
        let (base_dir, canon_base) = resolve_manifest_base_dir(Path::new("SHA256SUMS")).unwrap();
        assert_eq!(base_dir, Path::new("."));
        assert!(canon_base.is_absolute());

        // Nonexistent base directory must fail closed (not fall back to uncanonicalized path).
        assert!(
            resolve_manifest_base_dir(Path::new("/nonexistent_rust_fm_dir_xyz/SHA256SUMS")).is_err()
        );

        let dir = unique_temp_dir("security");
        let outside = unique_temp_dir("outside");
        let secret = outside.join("secret.txt");
        fs::write(&secret, b"top-secret").unwrap();
        let secret_hash = compute_sha256_only(&secret).unwrap();

        let escape_link = dir.join("escape.txt");
        std::os::unix::fs::symlink(&secret, &escape_link).unwrap();
        let sum_file = dir.join("SHA256SUMS");
        fs::write(&sum_file, format!("{secret_hash}  escape.txt\n")).unwrap();

        let verified = verify_sha256sum_file(&sum_file).unwrap();
        assert_eq!(verified.len(), 1);
        assert!(!verified[0].ok);
        assert!(verified[0].error.as_deref().unwrap().contains("symlink"));

        // Reject newline in filename when writing manifest.
        let nl_file = dir.join("bad\nname.txt");
        fs::write(&nl_file, b"abc").unwrap();
        assert!(write_sha256sum_file(&[nl_file], &dir.join("out.sha256")).is_err());

        // Reject FIFO (non-regular file) immediately without blocking.
        let fifo = dir.join("pipe.fifo");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(compute_all_hashes(&fifo).is_err());
            assert!(compute_sha256_only(&fifo).is_err());
            assert!(verify_sha256sum_file(&fifo).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }
}
