//! Which translation engine to use, saved in the per-user config directory
//! (`%APPDATA%\xiaobaiyun\settings.json` on Windows,
//! `$XDG_CONFIG_HOME/xiaobaiyun/settings.json` on Linux).
//! The API key is encrypted for the current user and never stored in plain text.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const CLAUDE_BASE: &str = "https://api.anthropic.com";
pub const CLAUDE_MODEL: &str = "claude-opus-5-5";
pub const OPENAI_BASE: &str = "https://api.openai.com/v1";
pub const LOCAL_BASE: &str = "http://localhost:11434/v1";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Free Google endpoint, raced with MyMemory.
    #[default]
    Google,
    /// An online LLM API.
    Api,
    /// A model served on this machine (Ollama, LM Studio, ...).
    Local,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Debug)]
#[serde(rename_all = "lowercase")]
pub enum ApiKind {
    #[default]
    Claude,
    /// Any OpenAI-compatible chat completions API (OpenAI, DeepSeek, Qwen, ...).
    OpenAi,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub engine: Engine,
    pub api_kind: ApiKind,
    pub api_base: String,
    pub api_key: String,
    pub api_model: String,
    pub local_base: String,
    pub local_model: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            engine: Engine::Google,
            api_kind: ApiKind::Claude,
            api_base: CLAUDE_BASE.into(),
            api_key: String::new(),
            api_model: CLAUDE_MODEL.into(),
            local_base: LOCAL_BASE.into(),
            local_model: String::new(),
        }
    }
}

/// On-disk form: the key is encrypted and hex-encoded.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Stored {
    engine: Engine,
    api_kind: ApiKind,
    api_base: String,
    api_key_protected: String,
    api_model: String,
    local_base: String,
    local_model: String,
}

/// A file in the app's data folder (created if missing).
#[cfg(target_os = "windows")]
pub fn data_file(name: &str) -> Option<PathBuf> {
    let appdata = PathBuf::from(std::env::var_os("APPDATA")?);
    let dir = appdata.join("xiaobaiyun");
    // Versions before the rename kept their data in "desk-translator".
    let old = appdata.join("desk-translator");
    if !dir.exists() && old.exists() {
        let _ = std::fs::rename(&old, &dir);
    }
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(name))
}

#[cfg(not(target_os = "windows"))]
pub fn data_file(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let dir = base.join("xiaobaiyun");
    std::fs::create_dir_all(&dir).ok()?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    Some(dir.join(name))
}

pub fn load() -> Settings {
    let defaults = Settings::default();
    let Some(stored) = data_file("settings.json")
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Stored>(&t).ok())
    else {
        return defaults;
    };
    let or = |v: String, d: &str| if v.trim().is_empty() { d.to_string() } else { v };
    Settings {
        engine: stored.engine,
        api_kind: stored.api_kind,
        api_base: or(stored.api_base, &defaults.api_base),
        api_key: unprotect(&stored.api_key_protected).unwrap_or_default(),
        api_model: or(stored.api_model, &defaults.api_model),
        local_base: or(stored.local_base, &defaults.local_base),
        local_model: stored.local_model,
    }
}

pub fn save(s: &Settings) -> Result<(), String> {
    let stored = Stored {
        engine: s.engine,
        api_kind: s.api_kind,
        api_base: s.api_base.trim().to_string(),
        api_key_protected: if s.api_key.is_empty() { String::new() } else { protect(s.api_key.trim())? },
        api_model: s.api_model.trim().to_string(),
        local_base: s.local_base.trim().to_string(),
        local_model: s.local_model.trim().to_string(),
    };
    let path = data_file("settings.json").ok_or("no config folder")?;
    let json = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn protect(secret: &str) -> Result<String, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};

    let mut data = secret.as_bytes().to_vec();
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_mut_ptr() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(&input, None, None, None, None, 0, &mut output).map_err(|e| e.to_string())?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
        let hex = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut _)));
        Ok(hex)
    }
}

#[cfg(target_os = "windows")]
fn unprotect(hex: &str) -> Option<String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};

    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut data: Vec<u8> =
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect::<Result<_, _>>().ok()?;
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_mut_ptr() };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&input, None, None, None, None, 0, &mut output).ok()?;
        let text =
            String::from_utf8_lossy(std::slice::from_raw_parts(output.pbData, output.cbData as usize)).into_owned();
        let _ = LocalFree(Some(HLOCAL(output.pbData as *mut _)));
        Some(text)
    }
}

/// On Linux, encrypts the API key with a machine- and user-bound key (derived
/// from `/etc/machine-id` + `$HOME` + `$USER`) using a random 16-byte nonce and
/// SHA-256 CTR + MAC, alongside `0600` file permissions on `settings.json`.
#[cfg(not(target_os = "windows"))]
fn protect(secret: &str) -> Result<String, String> {
    use std::io::Read;

    let mut nonce = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut nonce))
        .map_err(|e| format!("random nonce failed: {e}"))?;
    let key = machine_key();
    let plain = secret.as_bytes();
    let mut cipher = plain.to_vec();
    xor_keystream(&mut cipher, &key, &nonce);
    let tag = compute_tag(&key, &nonce, &cipher);

    let mut blob = Vec::with_capacity(16 + cipher.len() + 32);
    blob.extend_from_slice(&nonce);
    blob.extend_from_slice(&cipher);
    blob.extend_from_slice(&tag);
    let hex: String = blob.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("lx1:{hex}"))
}

#[cfg(not(target_os = "windows"))]
fn unprotect(encoded: &str) -> Option<String> {
    let hex = encoded.strip_prefix("lx1:")?;
    if hex.len() < (16 + 32) * 2 || !hex.len().is_multiple_of(2) {
        return None;
    }
    let blob: Vec<u8> =
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16)).collect::<Result<_, _>>().ok()?;
    let (nonce, rest) = blob.split_at(16);
    let (cipher, tag) = rest.split_at(rest.len() - 32);
    let key = machine_key();
    let expected = compute_tag(&key, nonce, cipher);
    let diff = tag.iter().zip(expected.iter()).fold(0u8, |acc, (&a, &b)| acc | (a ^ b));
    if diff != 0 {
        return None;
    }
    let mut plain = cipher.to_vec();
    xor_keystream(&mut plain, &key, nonce);
    String::from_utf8(plain).ok()
}

#[cfg(not(target_os = "windows"))]
fn machine_key() -> [u8; 32] {
    let mut material = Vec::new();
    material.extend_from_slice(b"xiaobaiyun-linux-key-v1\0");
    if let Ok(id) = std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
    {
        material.extend_from_slice(id.trim().as_bytes());
    }
    material.push(0);
    if let Ok(home) = std::env::var("HOME") {
        material.extend_from_slice(home.as_bytes());
    }
    material.push(0);
    if let Ok(user) = std::env::var("USER") {
        material.extend_from_slice(user.as_bytes());
    }
    sha256(&material)
}

#[cfg(not(target_os = "windows"))]
fn xor_keystream(buf: &mut [u8], key: &[u8; 32], nonce: &[u8]) {
    for (block_idx, chunk) in buf.chunks_mut(32).enumerate() {
        let mut input = Vec::with_capacity(32 + nonce.len() + 8);
        input.extend_from_slice(key);
        input.extend_from_slice(nonce);
        input.extend_from_slice(&(block_idx as u64).to_be_bytes());
        let stream = sha256(&input);
        for (b, s) in chunk.iter_mut().zip(stream.iter()) {
            *b ^= *s;
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn compute_tag(key: &[u8; 32], nonce: &[u8], cipher: &[u8]) -> [u8; 32] {
    let mut input = Vec::with_capacity(4 + 32 + nonce.len() + cipher.len());
    input.extend_from_slice(b"mac:");
    input.extend_from_slice(key);
    input.extend_from_slice(nonce);
    input.extend_from_slice(cipher);
    sha256(&input)
}

#[cfg(not(target_os = "windows"))]
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(all(test, not(target_os = "windows")))]
mod tests {
    use super::*;

    #[test]
    fn protect_round_trips_and_detects_tampering() {
        let secret = "sk-ant-test-secret-12345";
        let protected = protect(secret).expect("protect");
        assert!(protected.starts_with("lx1:"));
        assert!(!protected.contains(secret));
        assert_eq!(unprotect(&protected).as_deref(), Some(secret));
        // Flipping the last hex digit invalidates the tag.
        let mut tampered = protected.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == '0' { '1' } else { '0' });
        assert!(unprotect(&tampered).is_none());
    }
}
