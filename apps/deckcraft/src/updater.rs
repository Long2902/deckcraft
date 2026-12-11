//! Native desktop auto-updater backed by GitHub Releases (`Long2902/deckcraft`).
//!
//! Uses zero additional Cargo crates:
//! - OS-native HTTPS (`curl.exe` + PowerShell env-var fallback on Windows, `/usr/bin/curl` on macOS,
//!   `curl` on Linux)
//! - Pure safe-Rust FIPS 180-4 streaming SHA-256 verification against `SHA256SUMS.txt`
//! - Platform self-update helpers (Windows MSI, Windows Portable ZIP with `.bak` rollback,
//!   macOS DMG, Linux AppImage atomic swap with `xdg-open` fallback).

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::Read;
#[cfg(target_os = "windows")]
use std::io::Write;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;
#[cfg(target_os = "windows")]
use std::time::{SystemTime, UNIX_EPOCH};

use deckcraft_ui_egui::updater::{InstallKind, UpdateEvent, UpdateInfo, UpdaterService};
use serde_json::Value;

pub const DEFAULT_UPDATE_URL: &str = "https://api.github.com/repos/Long2902/deckcraft/releases/latest";
pub const ENV_UPDATE_URL: &str = "DUYLONG_UPDATE_URL";
pub const ENV_DISABLE_AUTO_UPDATE: &str = "DUYLONG_DISABLE_AUTO_UPDATE";

const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_SUMS_BYTES: usize = 256 * 1024;
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Construct the host [`UpdaterService`] to inject into `deckcraft_ui_egui::Services`.
pub fn service() -> UpdaterService {
    UpdaterService {
        check: Box::new(spawn_check),
        download: Box::new(spawn_download),
        apply: Box::new(|info, local_path, expected_sha256| execute_install(&info, Path::new(&local_path), &expected_sha256)),
    }
}

fn user_agent() -> String {
    format!("DuyLong-Powerpoint/{}", env!("CARGO_PKG_VERSION"))
}

fn endpoint_config() -> (String, bool) {
    match std::env::var(ENV_UPDATE_URL) {
        Ok(url) if !url.trim().is_empty() => (url.trim().to_string(), true),
        _ => (DEFAULT_UPDATE_URL.to_string(), false),
    }
}

fn spawn_check(ctx: egui::Context) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (url, custom) = endpoint_config();
        let current = env!("CARGO_PKG_VERSION");
        let kind = detect_install_kind();
        let event = match check_release_from(&url, current, kind, target_arch_tag(), custom) {
            Ok(Some(info)) => UpdateEvent::Available(info),
            Ok(None) => UpdateEvent::UpToDate { current_version: current.to_string() },
            Err(e) => UpdateEvent::Error(e),
        };
        let _ = tx.send(event);
        ctx.request_repaint();
    });
    rx
}

fn spawn_download(info: UpdateInfo, ctx: egui::Context) -> Receiver<UpdateEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let (_, custom) = endpoint_config();
        let dir = update_cache_dir();
        let res = download_and_verify(&info, &dir, custom, |downloaded, total| {
            let _ = tx.send(UpdateEvent::Progress { downloaded, total });
            ctx.request_repaint();
        });
        let event = match res {
            Ok((path, expected_sha256)) => UpdateEvent::ReadyToInstall { info, local_path: path.to_string_lossy().to_string(), expected_sha256 },
            Err(e) => UpdateEvent::Error(e),
        };
        let _ = tx.send(event);
        ctx.request_repaint();
    });
    rx
}

fn update_cache_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(base).join("DuyLong Powerpoint").join("updates");
        }
        std::env::temp_dir().join("duylong-powerpoint-updates")
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join("Library").join("Caches").join("DeckCraft").join("updates");
        }
        std::env::temp_dir().join("duylong-powerpoint-updates")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("deckcraft").join("updates");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(home).join(".cache").join("deckcraft").join("updates");
        }
        std::env::temp_dir().join("duylong-powerpoint-updates")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        std::env::temp_dir().join("duylong-powerpoint-updates")
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("create update dir {}: {e}", dir.display()))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("chmod update dir {}: {e}", dir.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir).map_err(|e| format!("create update dir {}: {e}", dir.display()))
    }
}

// ---------------------------------------------------------------------------------------------
// URL Security Validation

const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "uploads.github.com",
    "codeload.github.com",
];

fn is_valid_hostname_chars(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && !host.contains("..")
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

fn is_allowed_github_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if ALLOWED_GITHUB_HOSTS.contains(&lower.as_str()) {
        return true;
    }
    lower.ends_with(".githubusercontent.com") && is_valid_hostname_chars(&lower)
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid port `{raw}` in update URL"));
    }
    raw.parse::<u16>().map_err(|_| format!("invalid port `{raw}` in update URL"))
}

fn parse_authority(authority: &str) -> Result<(&str, Option<u16>, bool), String> {
    if authority.is_empty() || authority.contains('@') {
        return Err("update URL has invalid authority".into());
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, rest)) = after_open.split_once(']') else {
            return Err("update URL has unclosed IPv6 literal".into());
        };
        if ipv6.parse::<Ipv6Addr>().is_err() {
            return Err(format!("update URL has invalid IPv6 literal `[{ipv6}]`"));
        }
        let port = if rest.is_empty() {
            None
        } else if let Some(p) = rest.strip_prefix(':') {
            Some(parse_port(p)?)
        } else {
            return Err(format!("update URL has trailing characters after IPv6 literal `{authority}`"));
        };
        return Ok((ipv6, port, true));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(format!("update URL has malformed brackets in `{authority}`"));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(parse_port(p)?)),
        None => (authority, None),
    };
    if !is_valid_hostname_chars(host) {
        return Err(format!("update URL host `{host}` is invalid"));
    }
    Ok((host, port, false))
}

fn is_loopback_host(host: &str, is_ipv6: bool) -> bool {
    if is_ipv6 { host.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback()) } else { host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") }
}

/// Validate a URL for updater fetches/downloads.
///
/// In production (`allow_custom_origin == false`), strictly enforces `https://`, forbids userinfo
/// (`@`), control characters, whitespace, and non-443 ports, and requires a GitHub allowlist host.
/// When `DUYLONG_UPDATE_URL` overrides the endpoint (`allow_custom_origin == true`), allows any
/// valid `https://` host or loopback `http://` (`127.0.0.1` / `localhost` / `[::1]`) for offline tests.
pub fn validate_url(url: &str, allow_custom_origin: bool) -> Result<(), String> {
    if url.is_empty() || url.len() > 4096 {
        return Err("invalid update URL length".into());
    }
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("update URL contains forbidden whitespace or control characters".into());
    }
    let (is_https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("update URL must use https://".into());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port, is_ipv6) = parse_authority(authority)?;
    if allow_custom_origin {
        if is_https || is_loopback_host(host, is_ipv6) {
            return Ok(());
        }
        return Err("plaintext http:// is only permitted on loopback for custom update tests".into());
    }
    if !is_https {
        return Err("update URL must use https://".into());
    }
    if is_ipv6 {
        return Err("update URL host must be a GitHub hostname".into());
    }
    if let Some(p) = port
        && p != 443
    {
        return Err(format!("update URL uses disallowed port in `{authority}`"));
    }
    if is_allowed_github_host(host) { Ok(()) } else { Err(format!("update URL host `{host}` is not in the GitHub allowlist")) }
}

// ---------------------------------------------------------------------------------------------
// SemVer 2.0.0 Comparison

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreId {
    Num(u64),
    Alpha(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Alpha(a), PreId::Alpha(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Alpha(_)) => Ordering::Less,
            (PreId::Alpha(_), PreId::Num(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreId>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('v').or_else(|| s.strip_prefix('V')).unwrap_or(s);
        let without_build = match s.split_once('+') {
            Some((a, build)) => {
                if build.is_empty() || build.split('.').any(|id| id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
                    return None;
                }
                a
            }
            None => s,
        };
        let (core, pre_str) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let parse_num = |part: &str| -> Option<u64> {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
                return None;
            }
            part.parse::<u64>().ok()
        };
        let mut nums = core.split('.');
        let major = parse_num(nums.next()?)?;
        let minor = parse_num(nums.next()?)?;
        let patch = parse_num(nums.next()?)?;
        if nums.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return None;
            }
            for part in p.split('.') {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    if part.len() > 1 && part.starts_with('0') {
                        return None;
                    }
                    let n = part.parse::<u64>().ok()?;
                    pre.push(PreId::Num(n));
                } else {
                    pre.push(PreId::Alpha(part.to_string()));
                }
            }
        }
        Some(SemVer { major, minor, patch, pre })
    }

    pub fn display_clean(&self) -> String {
        if self.pre.is_empty() {
            format!("{}.{}.{}", self.major, self.minor, self.patch)
        } else {
            let p: Vec<String> = self
                .pre
                .iter()
                .map(|id| match id {
                    PreId::Num(n) => n.to_string(),
                    PreId::Alpha(s) => s.clone(),
                })
                .collect();
            format!("{}.{}.{}-{}", self.major, self.minor, self.patch, p.join("."))
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let c = a.cmp(b);
                        if c != Ordering::Equal {
                            return c;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ---------------------------------------------------------------------------------------------
// Pure Safe-Rust FIPS 180-4 Streaming SHA-256

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Streaming FIPS 180-4 SHA-256 hasher (safe Rust, zero external crates).
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            state: [0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            if let (Some(dst), Some(src)) = (self.buf.get_mut(self.buf_len..self.buf_len + take), data.get(..take)) {
                dst.copy_from_slice(src);
            }
            self.buf_len += take;
            data = data.get(take..).unwrap_or(&[]);
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for block in chunks {
            self.compress(block);
        }
        if !rem.is_empty() {
            if let Some(dst) = self.buf.get_mut(..rem.len()) {
                dst.copy_from_slice(rem);
            }
            self.buf_len = rem.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = (self.total_bytes as u128).wrapping_mul(8) as u64;
        if let Some(slot) = self.buf.get_mut(self.buf_len) {
            *slot = 0x80;
        }
        self.buf_len += 1;
        if self.buf_len > 56 {
            if let Some(tail) = self.buf.get_mut(self.buf_len..) {
                tail.fill(0);
            }
            let block = self.buf;
            self.compress(&block);
            self.buf.fill(0);
            self.buf_len = 0;
        } else if let Some(mid) = self.buf.get_mut(self.buf_len..56) {
            mid.fill(0);
        }
        if let Some(len_dst) = self.buf.get_mut(56..64) {
            len_dst.copy_from_slice(&bit_len.to_be_bytes());
        }
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            if let Some(dst) = out.get_mut(i * 4..i * 4 + 4) {
                dst.copy_from_slice(&word.to_be_bytes());
            }
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
        }
        hex
    }

    pub fn hash_file(path: &Path) -> Result<String, String> {
        let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| format!("read {}: {e}", path.display()))?;
            if n == 0 {
                break;
            }
            if let Some(slice) = buf.get(..n) {
                hasher.update(slice);
            }
        }
        Ok(hasher.finalize_hex())
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, word) in w.iter_mut().take(16).zip(block.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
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
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Extract the expected lowercase 64-hex SHA-256 hash for `asset_name` from a `SHA256SUMS.txt` body.
pub fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    let mut ci_match = None;
    for line in text.lines() {
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(file) = parts.next().map(|s| s.trim().trim_start_matches('*')) else {
            continue;
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let base = file.rsplit(['/', '\\']).next().unwrap_or(file);
        if base == asset_name {
            return Some(hash.to_ascii_lowercase());
        }
        if ci_match.is_none() && base.eq_ignore_ascii_case(asset_name) {
            ci_match = Some(hash.to_ascii_lowercase());
        }
    }
    ci_match
}

// ---------------------------------------------------------------------------------------------
// Platform Detection & Asset Selection

pub fn target_arch_tag() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    }
}

#[cfg(target_os = "windows")]
fn normalize_win_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    PathBuf::from(stripped.to_ascii_lowercase())
}

pub fn detect_install_kind() -> InstallKind {
    if let Ok(over) = std::env::var("DUYLONG_INSTALL_KIND") {
        match over.trim().to_ascii_lowercase().as_str() {
            "msi" => return InstallKind::WindowsMsi,
            "portable" | "portable_zip" => return InstallKind::WindowsPortableZip,
            "dmg" => return InstallKind::MacOsDmg,
            "appimage" => return InstallKind::LinuxAppImage,
            "browser" | "linux_manual" | "manual" => return InstallKind::BrowserRelease,
            _ => {}
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(exe) = std::env::current_exe() {
            let exe_norm = normalize_win_path(&exe);
            let under_dir = |var: &str| {
                std::env::var_os(var).filter(|v| !v.is_empty()).is_some_and(|dir| exe_norm.starts_with(normalize_win_path(Path::new(&dir))))
            };
            if under_dir("ProgramFiles") || under_dir("ProgramFiles(x86)") {
                return InstallKind::WindowsMsi;
            }
        }
        InstallKind::WindowsPortableZip
    }
    #[cfg(target_os = "macos")]
    {
        InstallKind::MacOsDmg
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty()) { InstallKind::LinuxAppImage } else { InstallKind::BrowserRelease }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        InstallKind::BrowserRelease
    }
}

struct ReleaseAsset {
    name: String,
    url: String,
    size: Option<u64>,
}

fn select_asset<'a>(assets: &'a [ReleaseAsset], kind: InstallKind, arch: &str) -> Option<&'a ReleaseAsset> {
    let arch_matches = |name_low: &str| match arch {
        "x64" => name_low.contains("x64") || name_low.contains("x86_64") || name_low.contains("amd64"),
        "arm64" => name_low.contains("arm64") || name_low.contains("aarch64"),
        "x86" => name_low.contains("x86") && !name_low.contains("x86_64"),
        other => name_low.contains(other),
    };
    match kind {
        InstallKind::WindowsMsi => assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                l.ends_with(".msi") && l.contains("windows") && arch_matches(&l)
            })
            .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".msi") && arch_matches(&a.name.to_ascii_lowercase())))
            .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".msi"))),
        InstallKind::WindowsPortableZip => assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                l.ends_with(".zip") && l.contains("windows") && l.contains("portable") && arch_matches(&l)
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let l = a.name.to_ascii_lowercase();
                    l.ends_with(".zip") && l.contains("windows") && arch_matches(&l)
                })
            }),
        InstallKind::MacOsDmg => assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                l.ends_with(".dmg") && arch_matches(&l)
            })
            .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".dmg"))),
        InstallKind::LinuxAppImage => assets
            .iter()
            .find(|a| {
                let l = a.name.to_ascii_lowercase();
                l.ends_with(".appimage") && arch_matches(&l)
            })
            .or_else(|| assets.iter().find(|a| a.name.to_ascii_lowercase().ends_with(".appimage"))),
        InstallKind::BrowserRelease => None,
    }
}

/// Parse GitHub Releases JSON and decide whether an update is available.
pub fn parse_release_json(
    json_bytes: &[u8],
    current_version: &str,
    install_kind: InstallKind,
    arch: &str,
    allow_custom_origin: bool,
) -> Result<Option<UpdateInfo>, String> {
    let v: Value = serde_json::from_slice(json_bytes).map_err(|e| format!("invalid release JSON: {e}"))?;
    if v.get("draft").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let tag_name = v
        .get("tag_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "release JSON missing `tag_name`".to_string())?
        .to_string();
    let latest = SemVer::parse(&tag_name).ok_or_else(|| format!("unparseable release version `{tag_name}`"))?;
    let current = SemVer::parse(current_version).ok_or_else(|| format!("unparseable current version `{current_version}`"))?;
    if latest <= current {
        return Ok(None);
    }
    let release_url = v.get("html_url").and_then(Value::as_str).unwrap_or("https://github.com/Long2902/deckcraft/releases").to_string();
    validate_url(&release_url, allow_custom_origin)?;

    let notes = v.get("body").and_then(Value::as_str).unwrap_or("").to_string();
    let mut assets = Vec::new();
    let mut sha256sums_url = None;
    for a in v.get("assets").and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(url)) = (a.get("name").and_then(Value::as_str), a.get("browser_download_url").and_then(Value::as_str)) else {
            continue;
        };
        if name.contains('/') || name.contains('\\') || name.contains('\0') || name.contains("..") {
            continue;
        }
        if validate_url(url, allow_custom_origin).is_err() {
            continue;
        }
        if name.eq_ignore_ascii_case("SHA256SUMS.txt") {
            sha256sums_url = Some(url.to_string());
            continue;
        }
        assets.push(ReleaseAsset { name: name.to_string(), url: url.to_string(), size: a.get("size").and_then(Value::as_u64) });
    }
    let chosen = select_asset(&assets, install_kind, arch);
    Ok(Some(UpdateInfo {
        current_version: current.display_clean(),
        latest_version: latest.display_clean(),
        tag_name,
        release_url,
        notes,
        asset_name: chosen.map(|a| a.name.clone()),
        asset_url: chosen.map(|a| a.url.clone()),
        asset_size: chosen.and_then(|a| a.size),
        sha256sums_url,
        install_kind,
    }))
}

pub fn check_release_from(
    url: &str,
    current_version: &str,
    install_kind: InstallKind,
    arch: &str,
    allow_custom_origin: bool,
) -> Result<Option<UpdateInfo>, String> {
    validate_url(url, allow_custom_origin)?;
    let bytes = http_get_bytes(url, allow_custom_origin, MAX_JSON_BYTES)?;
    parse_release_json(&bytes, current_version, install_kind, arch, allow_custom_origin)
}

fn sanitize_asset_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") || trimmed.starts_with('.') {
        return Err(format!("unsafe release asset filename `{name}`"));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
        return Err(format!("invalid characters in release asset filename `{name}`"));
    }
    Ok(trimmed.to_string())
}

/// Download the selected release asset to `dir`, strictly verify it against `SHA256SUMS.txt`
/// (refusing unverified downloads and deleting `.part.<pid>` on missing/mismatch), and move it
/// into place. Returns `(final_path, expected_sha256)`.
pub fn download_and_verify(
    info: &UpdateInfo,
    dir: &Path,
    allow_custom_origin: bool,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(PathBuf, String), String> {
    let asset_url = info.asset_url.as_deref().ok_or_else(|| "no downloadable installer asset for this platform".to_string())?;
    let raw_name = info.asset_name.as_deref().ok_or_else(|| "missing asset filename".to_string())?;
    let safe_name = sanitize_asset_filename(raw_name)?;
    validate_url(asset_url, allow_custom_origin)?;

    let sums_url =
        info.sha256sums_url.as_deref().ok_or_else(|| "release is missing SHA256SUMS.txt; refusing unverified update download".to_string())?;
    validate_url(sums_url, allow_custom_origin)?;

    ensure_private_dir(dir)?;
    let final_path = dir.join(&safe_name);
    let part_path = dir.join(format!("{safe_name}.part.{}", std::process::id()));
    let _ = fs::remove_file(&part_path);

    if let Err(e) = http_download_file(asset_url, &part_path, allow_custom_origin, info.asset_size, &mut on_progress) {
        let _ = fs::remove_file(&part_path);
        return Err(e);
    }

    let sums_bytes = http_get_bytes(sums_url, allow_custom_origin, MAX_SUMS_BYTES).inspect_err(|_| {
        let _ = fs::remove_file(&part_path);
    })?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected = parse_sha256sums(&sums_text, &safe_name).ok_or_else(|| {
        let _ = fs::remove_file(&part_path);
        format!("SHA256SUMS.txt has no entry for `{safe_name}`")
    })?;
    let actual = Sha256::hash_file(&part_path).inspect_err(|_| {
        let _ = fs::remove_file(&part_path);
    })?;
    if actual != expected {
        let _ = fs::remove_file(&part_path);
        return Err(format!("SHA-256 checksum mismatch for `{safe_name}` (expected {expected}, got {actual})"));
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("finalize download {}: {e}", final_path.display())
    })?;
    Ok((final_path, expected))
}

// ---------------------------------------------------------------------------------------------
// OS-Native HTTPS Transport (zero external crates)

fn curl_binary() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "curl.exe"
    }
    #[cfg(target_os = "macos")]
    {
        "/usr/bin/curl"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "curl"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        "curl"
    }
}

fn configure_hidden(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

fn curl_proto_args(url: &str, allow_custom_origin: bool) -> (&'static str, &'static str) {
    if url.starts_with("https://") {
        ("=https", "=https")
    } else if allow_custom_origin {
        ("=http,https", "=http,https")
    } else {
        ("=https", "=https")
    }
}

fn http_get_bytes(url: &str, allow_custom_origin: bool, max_bytes: usize) -> Result<Vec<u8>, String> {
    let (proto, redir) = curl_proto_args(url, allow_custom_origin);
    let ua = user_agent();
    let mut cmd = Command::new(curl_binary());
    configure_hidden(&mut cmd);
    cmd.args([
        "-fsSL",
        "--connect-timeout",
        "15",
        "--max-time",
        "30",
        "--max-redirs",
        "5",
        "--proto",
        proto,
        "--proto-redir",
        redir,
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        &format!("User-Agent: {ua}"),
        "--",
        url,
    ]);
    match cmd.output() {
        Ok(out) if out.status.success() => {
            if out.stdout.len() > max_bytes {
                return Err(format!("response exceeded {max_bytes} bytes"));
            }
            Ok(out.stdout)
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() { format!("HTTP fetch failed ({})", out.status) } else { err })
        }
        Err(e) => {
            #[cfg(target_os = "windows")]
            if e.kind() == std::io::ErrorKind::NotFound {
                return powershell_get_bytes(url, &ua, allow_custom_origin, max_bytes);
            }
            Err(format!("failed to run {}: {e}", curl_binary()))
        }
    }
}

fn http_download_file(
    url: &str,
    dest: &Path,
    allow_custom_origin: bool,
    total_size: Option<u64>,
    on_progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let (proto, redir) = curl_proto_args(url, allow_custom_origin);
    let ua = user_agent();
    let mut cmd = Command::new(curl_binary());
    configure_hidden(&mut cmd);
    cmd.args([
        "-fsSL",
        "--connect-timeout",
        "15",
        "--max-time",
        "600",
        "--max-redirs",
        "5",
        "--proto",
        proto,
        "--proto-redir",
        redir,
        "-H",
        &format!("User-Agent: {ua}"),
        "-o",
    ])
    .arg(dest)
    .args(["--", url])
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    match cmd.spawn() {
        Ok(mut child) => {
            let mut last_reported = 0u64;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        let final_len = fs::metadata(dest).map(|m| m.len()).unwrap_or(last_reported);
                        on_progress(final_len, total_size);
                        if status.success() {
                            return Ok(());
                        }
                        let mut err = String::new();
                        if let Some(mut stderr) = child.stderr.take() {
                            let _ = stderr.read_to_string(&mut err);
                        }
                        let err = err.trim();
                        return Err(if err.is_empty() { format!("download failed ({status})") } else { err.to_string() });
                    }
                    Ok(None) => {
                        let cur = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
                        if cur != last_reported {
                            last_reported = cur;
                            on_progress(cur, total_size);
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => return Err(format!("download wait failed: {e}")),
                }
            }
        }
        Err(e) => {
            #[cfg(target_os = "windows")]
            if e.kind() == std::io::ErrorKind::NotFound {
                return powershell_download_file(url, dest, &ua, allow_custom_origin, None);
            }
            Err(format!("failed to spawn {}: {e}", curl_binary()))
        }
    }
}

#[cfg(target_os = "windows")]
fn powershell_get_bytes(url: &str, ua: &str, allow_custom_origin: bool, max_bytes: usize) -> Result<Vec<u8>, String> {
    let dir = update_cache_dir();
    ensure_private_dir(&dir)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = dir.join(format!("resp-{}-{stamp}.tmp", std::process::id()));
    let res = powershell_download_file(url, &tmp, ua, allow_custom_origin, Some(max_bytes))
        .and_then(|()| fs::read(&tmp).map_err(|e| format!("read response: {e}")));
    let _ = fs::remove_file(&tmp);
    let bytes = res?;
    if bytes.len() > max_bytes {
        return Err(format!("response exceeded {max_bytes} bytes"));
    }
    Ok(bytes)
}

#[cfg(target_os = "windows")]
fn powershell_download_file(url: &str, dest: &Path, ua: &str, allow_custom_origin: bool, max_bytes: Option<usize>) -> Result<(), String> {
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor 3072
$current = $env:DUYLONG_DL_URL
$outFile = $env:DUYLONG_DL_OUT
$ua = $env:DUYLONG_DL_UA
$allowCustom = ($env:DUYLONG_ALLOW_CUSTOM_ORIGIN -eq '1')
$maxBytes = [int64]$env:DUYLONG_DL_MAX_BYTES
$requireHttps = $current.StartsWith('https://', [StringComparison]::OrdinalIgnoreCase)
$allowedHosts = @(
  'api.github.com',
  'github.com',
  'objects.githubusercontent.com',
  'release-assets.githubusercontent.com',
  'uploads.github.com',
  'codeload.github.com'
)
function Test-RedirectUri([Uri]$u) {
  if (-not [string]::IsNullOrEmpty($u.UserInfo)) {
    throw 'Refused URL with embedded userinfo'
  }
  if ($u.Scheme -ne 'https' -and $u.Scheme -ne 'http') {
    throw "Refused unsupported scheme $($u.Scheme)"
  }
  if ($requireHttps -and ($u.Scheme -ne 'https')) {
    throw "Refused HTTPS-to-$($u.Scheme) redirect downgrade"
  }
  if (-not $allowCustom) {
    if ($u.Scheme -ne 'https') { throw "Refused non-HTTPS URL ($($u.Scheme))" }
    if (-not $u.IsDefaultPort -and $u.Port -ne 443) { throw "Refused disallowed port $($u.Port)" }
    $h = $u.Host.ToLowerInvariant()
    if (-not ($allowedHosts -contains $h -or $h.EndsWith('.githubusercontent.com'))) {
      throw "Refused redirect to untrusted host $h"
    }
  } elseif ($u.Scheme -eq 'http' -and -not $u.IsLoopback) {
    throw "Refused non-loopback HTTP redirect to $($u.Host)"
  }
}
$hops = 0
$resp = $null
try {
  while ($true) {
    $uri = [Uri]$current
    Test-RedirectUri $uri
    $req = [System.Net.HttpWebRequest]::Create($uri)
    $req.Method = 'GET'
    $req.AllowAutoRedirect = $false
    $req.UserAgent = $ua
    $req.Accept = 'application/vnd.github+json'
    $req.Timeout = 30000
    $req.ReadWriteTimeout = 600000
    try {
      $resp = [System.Net.HttpWebResponse]$req.GetResponse()
    } catch [System.Net.WebException] {
      if ($_.Exception.Response) {
        $resp = [System.Net.HttpWebResponse]$_.Exception.Response
      } else {
        throw
      }
    }
    $code = [int]$resp.StatusCode
    if ($code -in 301, 302, 303, 307, 308) {
      $loc = $resp.Headers['Location']
      $resp.Close()
      $resp = $null
      if ([string]::IsNullOrEmpty($loc)) { throw "Redirect $code missing Location header" }
      $hops++
      if ($hops -gt 5) { throw 'Too many redirects' }
      $nextUri = New-Object Uri($uri, $loc)
      $current = $nextUri.AbsoluteUri
      continue
    }
    if ($code -lt 200 -or $code -ge 300) {
      throw "HTTP status $code"
    }
    $inStream = $resp.GetResponseStream()
    $outStream = [System.IO.File]::Create($outFile)
    try {
      $buf = New-Object byte[] 65536
      [int64]$total = 0
      while (($read = $inStream.Read($buf, 0, $buf.Length)) -gt 0) {
        $total += $read
        if ($maxBytes -gt 0 -and $total -gt $maxBytes) {
          throw "response exceeded $maxBytes bytes"
        }
        $outStream.Write($buf, 0, $read)
      }
    } finally {
      $outStream.Dispose()
      $inStream.Dispose()
    }
    break
  }
} finally {
  if ($resp) { $resp.Close() }
}
"#;
    let mut cmd = Command::new("powershell.exe");
    configure_hidden(&mut cmd);
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", SCRIPT])
        .env("DUYLONG_DL_URL", url)
        .env("DUYLONG_DL_OUT", dest)
        .env("DUYLONG_DL_UA", ua)
        .env("DUYLONG_ALLOW_CUSTOM_ORIGIN", if allow_custom_origin { "1" } else { "0" })
        .env("DUYLONG_DL_MAX_BYTES", max_bytes.unwrap_or(0).to_string());
    let out = cmd.output().map_err(|e| format!("failed to run powershell.exe: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let _ = fs::remove_file(dest);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("PowerShell download failed ({})", out.status) } else { err })
    }
}

// ---------------------------------------------------------------------------------------------
// Self-Update Execution

fn verify_file_sha256(local_path: &Path, expected_sha256: &str) -> Result<(), String> {
    if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("missing or invalid expected SHA-256 digest".into());
    }
    let actual = Sha256::hash_file(local_path)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!("pre-install SHA-256 verification failed for {} (expected {expected_sha256}, got {actual})", local_path.display()));
    }
    Ok(())
}

/// Apply the verified update package at `local_path`, re-verifying `expected_sha256` immediately
/// before launching any installer or replacing binaries.
/// Returns `Ok(true)` if the running app should exit cleanly so the detached updater can replace it,
/// or `Ok(false)` if an external viewer/page was opened and the app may stay running.
pub fn execute_install(info: &UpdateInfo, local_path: &Path, expected_sha256: &str) -> Result<bool, String> {
    if info.install_kind == InstallKind::BrowserRelease {
        let (_, custom) = endpoint_config();
        validate_url(&info.release_url, custom)?;
        open_external(&info.release_url)?;
        return Ok(false);
    }
    verify_file_sha256(local_path, expected_sha256)?;
    match info.install_kind {
        InstallKind::WindowsMsi => install_windows_msi(local_path),
        InstallKind::WindowsPortableZip => install_windows_portable(local_path),
        InstallKind::MacOsDmg => install_macos_dmg(local_path),
        InstallKind::LinuxAppImage => install_linux_appimage(info, local_path),
        InstallKind::BrowserRelease => Ok(false),
    }
}

#[cfg(target_os = "windows")]
fn write_temp_script(prefix: &str, ext: &str, contents: &str) -> Result<PathBuf, String> {
    let dir = update_cache_dir();
    ensure_private_dir(&dir)?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = dir.join(format!("{prefix}-{}-{stamp}.{ext}", std::process::id()));
    let mut f = File::create(&path).map_err(|e| format!("create script {}: {e}", path.display()))?;
    f.write_all(contents.as_bytes()).map_err(|e| format!("write script {}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(target_os = "windows")]
fn install_windows_msi(msi_path: &Path) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;

    let msi_str = msi_path.to_str().ok_or_else(|| "MSI path is not valid UTF-8".to_string())?;
    if msi_str.is_empty() || msi_str.contains('"') || msi_str.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("MSI path contains forbidden characters".into());
    }

    const SCRIPT: &str = r#"
param(
  [int]$WaitPid,
  [string]$MsiPath,
  [string]$RelaunchExe
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($MsiPath) -or $MsiPath.IndexOf('"') -ge 0 -or ($MsiPath -match '[\x00-\x1F\x7F]')) {
  throw 'Invalid MSI path'
}
try { Wait-Process -Id $WaitPid -Timeout 30 -ErrorAction SilentlyContinue } catch {}
$quotedMsi = '"' + $MsiPath + '"'
$p = Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/i', $quotedMsi, '/passive', '/norestart') -Wait -PassThru
$code = $p.ExitCode
if ($code -eq 0 -and $RelaunchExe -and (Test-Path -LiteralPath $RelaunchExe)) {
  Start-Process -FilePath $RelaunchExe
}
"#;
    let script = write_temp_script("duylong-msi", "ps1", SCRIPT)?;
    let exe = std::env::current_exe().unwrap_or_default();
    Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script)
        .args(["-WaitPid", &std::process::id().to_string(), "-MsiPath"])
        .arg(msi_path)
        .arg("-RelaunchExe")
        .arg(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn MSI installer helper: {e}"))?;
    Ok(true)
}

#[cfg(not(target_os = "windows"))]
fn install_windows_msi(_msi_path: &Path) -> Result<bool, String> {
    Err("Windows MSI install is only supported on Windows".into())
}

#[cfg(any(target_os = "windows", test))]
fn validate_portable_exe_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty()
        || name.trim() == "."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(format!("invalid portable executable name `{name}`"));
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
fn windows_portable_script() -> &'static str {
    r#"
param(
  [int]$WaitPid,
  [string]$ZipPath,
  [string]$InstallDir,
  [string]$ExeName
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($ExeName) -or $ExeName.Trim() -eq '.' -or $ExeName.Contains('/') -or $ExeName.Contains('\') -or $ExeName.Contains(':') -or $ExeName.Contains('..') -or ($ExeName -match '[\x00-\x1F\x7F-\x9F]')) {
  if ($PSCommandPath) { Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue }
  throw "Invalid executable name: $ExeName"
}
try { Wait-Process -Id $WaitPid -Timeout 30 -ErrorAction SilentlyContinue } catch {}
Start-Sleep -Milliseconds 400
$stageParent = [IO.Path]::GetDirectoryName($ZipPath)
if (-not $stageParent) { $stageParent = [IO.Path]::GetTempPath() }
$stage = Join-Path $stageParent ("duylong-portable-stage-" + [Guid]::NewGuid().ToString('N'))
[IO.Directory]::CreateDirectory($stage) | Out-Null
$backedUp = @()
$created = @()
try {
  Expand-Archive -LiteralPath $ZipPath -DestinationPath $stage -Force
  $stageFiles = @(Get-ChildItem -LiteralPath $stage -Recurse -File)
  $guiFile = $stageFiles | Where-Object { $_.Name -ieq 'deckcraft.exe' } | Select-Object -First 1
  if (-not $guiFile) {
    $guiFile = $stageFiles | Where-Object { $_.Name -ieq $ExeName } | Select-Object -First 1
  }
  if (-not $guiFile) {
    throw "Updated executable (deckcraft.exe or $ExeName) not found in archive"
  }
  $srcDir = $guiFile.Directory.FullName
  $isCanonical = ($ExeName -ieq 'deckcraft.exe')
  $targetExe = Join-Path $InstallDir $ExeName
  $ops = @()
  $ops += [pscustomobject]@{ Src = $guiFile.FullName; Dst = $targetExe }

  $cliFile = Join-Path $srcDir 'deckcraft-cli.exe'
  if ((Test-Path -LiteralPath $cliFile -PathType Leaf) -and ($cliFile -ine $guiFile.FullName)) {
    $stem = [IO.Path]::GetFileNameWithoutExtension($ExeName)
    $cliCandidates = @()
    if (-not [string]::IsNullOrWhiteSpace($stem)) {
      $cliCandidates += @("$stem CLI.exe", "$stem-cli.exe", "${stem}cli.exe")
    }
    $cliCandidates += 'deckcraft-cli.exe'
    $seenCli = @{}
    $matchedCli = $false
    foreach ($cand in $cliCandidates) {
      if ([string]::IsNullOrWhiteSpace($cand) -or ($cand -ieq $ExeName)) { continue }
      $key = $cand.ToLowerInvariant()
      if ($seenCli.ContainsKey($key)) { continue }
      $seenCli[$key] = $true
      $candDst = Join-Path $InstallDir $cand
      if (Test-Path -LiteralPath $candDst -PathType Leaf) {
        $ops += [pscustomobject]@{ Src = $cliFile; Dst = $candDst }
        $matchedCli = $true
      }
    }
    if (-not $matchedCli -and $isCanonical) {
      $ops += [pscustomobject]@{ Src = $cliFile; Dst = (Join-Path $InstallDir 'deckcraft-cli.exe') }
    }
  }

  foreach ($f in @(Get-ChildItem -LiteralPath $srcDir -File | Where-Object { $_.Extension -ine '.exe' })) {
    if ($f.Name -ieq $ExeName) { continue }
    $dst = Join-Path $InstallDir $f.Name
    if ($isCanonical -or (Test-Path -LiteralPath $dst -PathType Leaf)) {
      $ops += [pscustomobject]@{ Src = $f.FullName; Dst = $dst }
    }
  }

  foreach ($op in $ops) {
    if (Test-Path -LiteralPath $op.Dst) {
      $bak = "$($op.Dst).bak"
      for ($attempt = 1; $attempt -le 10; $attempt++) {
        try {
          if (Test-Path -LiteralPath $bak) {
            Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
          }
          Move-Item -LiteralPath $op.Dst -Destination $bak -Force
          break
        } catch {
          if ($attempt -eq 10) { throw }
          Start-Sleep -Milliseconds 300
        }
      }
      $backedUp += ,@($op.Dst, $bak)
    } else {
      $created += $op.Dst
    }
  }

  foreach ($op in $ops) {
    Copy-Item -LiteralPath $op.Src -Destination $op.Dst -Force
  }

  foreach ($pair in $backedUp) {
    Remove-Item -LiteralPath $pair[1] -Force -ErrorAction SilentlyContinue
  }
  $backedUp = @()
  $created = @()
  Remove-Item -LiteralPath $ZipPath -Force -ErrorAction SilentlyContinue
} catch {
  foreach ($pair in $backedUp) {
    $dst = $pair[0]
    $bak = $pair[1]
    if (Test-Path -LiteralPath $bak) {
      if (Test-Path -LiteralPath $dst) {
        Remove-Item -LiteralPath $dst -Force -ErrorAction SilentlyContinue
      }
      Move-Item -LiteralPath $bak -Destination $dst -Force -ErrorAction SilentlyContinue
    }
  }
  foreach ($path in $created) {
    if (Test-Path -LiteralPath $path) {
      Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
    }
  }
  throw
} finally {
  if (Test-Path -LiteralPath $stage) {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
  }
  if ($PSCommandPath) {
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
  }
}
$targetExe = Join-Path $InstallDir $ExeName
if (Test-Path -LiteralPath $targetExe) {
  Start-Process -FilePath $targetExe
}
"#
}

#[cfg(target_os = "windows")]
fn install_windows_portable(zip_path: &Path) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let install_dir = exe.parent().ok_or_else(|| "cannot resolve installation folder".to_string())?;
    let exe_name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("deckcraft.exe");
    validate_portable_exe_name(exe_name)?;
    let script = write_temp_script("duylong-portable", "ps1", windows_portable_script())?;
    Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script)
        .args(["-WaitPid", &std::process::id().to_string(), "-ZipPath"])
        .arg(zip_path)
        .arg("-InstallDir")
        .arg(install_dir)
        .args(["-ExeName", exe_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn portable updater helper: {e}"))?;
    Ok(true)
}

#[cfg(not(target_os = "windows"))]
fn install_windows_portable(_zip_path: &Path) -> Result<bool, String> {
    Err("Windows portable install is only supported on Windows".into())
}

#[cfg(target_os = "macos")]
fn install_macos_dmg(dmg_path: &Path) -> Result<bool, String> {
    Command::new("/usr/bin/open")
        .arg(dmg_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("open DMG: {e}"))?;
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
fn install_macos_dmg(_dmg_path: &Path) -> Result<bool, String> {
    Err("macOS DMG install is only supported on macOS".into())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install_linux_appimage(info: &UpdateInfo, downloaded: &Path) -> Result<bool, String> {
    use std::os::unix::fs::PermissionsExt;

    let Some(appimage_os) = std::env::var_os("APPIMAGE").filter(|v| !v.is_empty()) else {
        let (_, custom) = endpoint_config();
        validate_url(&info.release_url, custom)?;
        open_external(&info.release_url)?;
        return Ok(false);
    };
    let target = PathBuf::from(appimage_os);
    let Some(parent) = target.parent() else {
        let (_, custom) = endpoint_config();
        validate_url(&info.release_url, custom)?;
        open_external(&info.release_url)?;
        return Ok(false);
    };
    let staged = parent.join(format!(".{}.new", target.file_name().and_then(|n| n.to_str()).unwrap_or("deckcraft.AppImage")));
    let backup = parent.join(format!(".{}.bak", target.file_name().and_then(|n| n.to_str()).unwrap_or("deckcraft.AppImage")));
    if fs::copy(downloaded, &staged).is_err() {
        let (_, custom) = endpoint_config();
        if validate_url(&info.release_url, custom).is_ok() {
            let _ = open_external(&info.release_url);
        }
        return Ok(false);
    }
    if let Err(e) = fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)) {
        let _ = fs::remove_file(&staged);
        return Err(format!("chmod AppImage: {e}"));
    }
    let _ = fs::remove_file(&backup);
    let had_backup = fs::hard_link(&target, &backup).is_ok() || fs::copy(&target, &backup).is_ok();
    if let Err(e) = fs::rename(&staged, &target) {
        let _ = fs::remove_file(&staged);
        if had_backup {
            let _ = fs::rename(&backup, &target);
        }
        return Err(format!("replace AppImage: {e}"));
    }
    let _ = fs::remove_file(&backup);
    let _ = fs::remove_file(downloaded);
    Command::new(&target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("relaunch AppImage: {e}"))?;
    Ok(true)
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn install_linux_appimage(_info: &UpdateInfo, _downloaded: &Path) -> Result<bool, String> {
    Err("Linux AppImage install is only supported on Linux".into())
}

fn open_external(target: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/open");
        c.arg(target);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = Command::new("rundll32.exe");
        configure_hidden(&mut c);
        c.args(["url.dll,FileProtocolHandler", target]);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(target);
        c
    };
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map_err(|e| format!("open `{target}`: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    use super::*;

    #[test]
    fn semver_parsing_and_ordering() {
        assert_eq!(SemVer::parse("v0.9.0"), SemVer::parse("0.9.0"));
        assert_eq!(SemVer::parse("V1.2.3+build.99"), SemVer::parse("1.2.3"));
        assert!(SemVer::parse("v0.9.1").unwrap() > SemVer::parse("0.9.0").unwrap());
        assert!(SemVer::parse("1.0.0").unwrap() > SemVer::parse("1.0.0-rc.1").unwrap());
        assert!(SemVer::parse("1.0.0-rc.10").unwrap() > SemVer::parse("1.0.0-rc.2").unwrap());
        assert!(SemVer::parse("1.0.0-alpha.1").unwrap() > SemVer::parse("1.0.0-alpha").unwrap());
        assert!(SemVer::parse("1.0.0-beta").unwrap() > SemVer::parse("1.0.0-1").unwrap());
        assert!(SemVer::parse("not-a-ver").is_none());
        assert!(SemVer::parse("1.2").is_none());
        assert!(SemVer::parse("1.2.3-").is_none());
        assert!(SemVer::parse("1.2.3+").is_none());
        // Strict prerelease charset & leading-zero rules
        assert!(SemVer::parse("1.0.0-rc_1").is_none());
        assert!(SemVer::parse("1.0.0-rc!1").is_none());
        assert!(SemVer::parse("1.0.0-01").is_none());
        assert!(SemVer::parse("01.0.0").is_none());
        assert!(SemVer::parse("1.0.0-rc-1.0").is_some());
    }

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
        let hash_str = |s: &[u8]| {
            let mut h = Sha256::new();
            h.update(s);
            h.finalize_hex()
        };
        assert_eq!(hash_str(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hash_str(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hash_str(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Streaming chunks for 1,000,000 'a' bytes (NIST vector).
        let mut h = Sha256::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            h.update(&chunk);
        }
        assert_eq!(h.finalize_hex(), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn parse_sha256sums_skips_malformed_lines() {
        let good = "a".repeat(64);
        let text = format!(
            "\u{feff}{good}  deckcraft-bom.msi\nnot-a-valid-line-without-spaces\nshort  other.msi\n{good}  *deckcraft-0.9.1-windows-x64.msi\n"
        );
        assert_eq!(parse_sha256sums(&text, "deckcraft-bom.msi").as_deref(), Some(good.as_str()));
        assert_eq!(parse_sha256sums(&text, "deckcraft-0.9.1-windows-x64.msi").as_deref(), Some(good.as_str()));
    }

    #[test]
    fn url_security_allowlist_and_bypass_rejection() {
        assert!(validate_url(DEFAULT_UPDATE_URL, false).is_ok());
        assert!(validate_url("https://github.com/Long2902/deckcraft/releases/download/v1.0.0/app.msi", false).is_ok());
        assert!(validate_url("https://objects.githubusercontent.com/some/path", false).is_ok());
        assert!(validate_url("https://release-assets.githubusercontent.com/some/path", false).is_ok());

        // Reject plaintext HTTP, non-GitHub hosts, userinfo @ bypass, bad ports, file://, control chars, IPv6 garbage.
        assert!(validate_url("http://api.github.com/repos/Long2902/deckcraft/releases/latest", false).is_err());
        assert!(validate_url("https://evil.example/app.msi", false).is_err());
        assert!(validate_url("https://github.com@evil.example/app.msi", false).is_err());
        assert!(validate_url("https://api.github.com:8443/repos", false).is_err());
        assert!(validate_url("file:///etc/passwd", false).is_err());
        assert!(validate_url("https://github.com/a\nb", false).is_err());
        assert!(validate_url("http://127.0.0.1:8080/latest.json", false).is_err());
        assert!(validate_url("https://[::1]/latest.json", false).is_err());

        // Custom override allows loopback HTTP and valid HTTPS, still rejects non-loopback HTTP, file://, and IPv6 trailing garbage.
        assert!(validate_url("http://127.0.0.1:8080/latest.json", true).is_ok());
        assert!(validate_url("http://localhost:9000/file.zip", true).is_ok());
        assert!(validate_url("http://[::1]:8080/file.zip", true).is_ok());
        assert!(validate_url("http://[::1]evil/file.zip", true).is_err());
        assert!(validate_url("https://[::1]evil:443/file.zip", true).is_err());
        assert!(validate_url("https://example.com:notaport/file.zip", true).is_err());
        assert!(validate_url("http://evil.example/file.zip", true).is_err());
        assert!(validate_url("file:///tmp/x", true).is_err());

        // Always keep --proto-redir =https for https:// URLs, even in custom-origin mode.
        assert_eq!(curl_proto_args("https://example.com/x", true), ("=https", "=https"));
        assert_eq!(curl_proto_args("http://127.0.0.1:8080/x", true), ("=http,https", "=http,https"));
        assert_eq!(curl_proto_args("http://127.0.0.1:8080/x", false), ("=https", "=https"));
    }

    #[test]
    fn draft_releases_and_path_traversal_assets_are_ignored() {
        let json = br#"{"tag_name":"v9.9.9","draft":true,"html_url":"https://github.com/Long2902/deckcraft/releases/tag/v9.9.9","assets":[]}"#;
        let res = parse_release_json(json, "0.9.0", InstallKind::WindowsMsi, "x64", false).unwrap();
        assert!(res.is_none());

        let traversal = br#"{
            "tag_name": "v9.9.9",
            "draft": false,
            "html_url": "https://github.com/Long2902/deckcraft/releases/tag/v9.9.9",
            "assets": [
                {"name": "../evil-windows-x64.msi", "browser_download_url": "https://github.com/Long2902/deckcraft/releases/download/v9.9.9/evil.msi"},
                {"name": "sub\\evil-windows-x64.msi", "browser_download_url": "https://github.com/Long2902/deckcraft/releases/download/v9.9.9/evil2.msi"}
            ]
        }"#;
        let info = parse_release_json(traversal, "0.9.0", InstallKind::WindowsMsi, "x64", false).unwrap().unwrap();
        assert!(info.asset_name.is_none(), "assets containing path separators must be rejected");
    }

    struct LocalServer {
        base_url: String,
        routes: Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LocalServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let routes: Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>> = Arc::new(std::sync::Mutex::new(HashMap::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();
            let routes2 = routes.clone();
            let handle = thread::spawn(move || {
                while !stop2.load(AtomicOrdering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut req_line = String::new();
                            let mut reader = BufReader::new(&stream);
                            let _ = reader.read_line(&mut req_line);
                            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                            let body = routes2.lock().unwrap().get(path).cloned();
                            if let Some(body) = body {
                                let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                let _ = stream.write_all(header.as_bytes());
                                let _ = stream.write_all(&body);
                            } else {
                                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            }
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(10)),
                        Err(_) => break,
                    }
                }
            });
            LocalServer { base_url: format!("http://127.0.0.1:{}", addr.port()), routes, stop, handle: Some(handle) }
        }

        fn route(&self, path: impl Into<String>, body: Vec<u8>) {
            self.routes.lock().unwrap().insert(path.into(), body);
        }
    }

    impl Drop for LocalServer {
        fn drop(&mut self) {
            self.stop.store(true, AtomicOrdering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn offline_http_check_download_and_sha256_verification_and_mismatch_cleanup() {
        let payload = b"synthetic-duylong-installer-payload-v0.9.1".to_vec();
        let mut h = Sha256::new();
        h.update(&payload);
        let good_sha = h.finalize_hex();
        let bad_sha = "0".repeat(64);

        let asset_name = "deckcraft-0.9.1-windows-x64.msi";
        let part_name = format!("{asset_name}.part.{}", std::process::id());
        let srv = LocalServer::start();
        let base_url = srv.base_url.clone();
        srv.route(format!("/{asset_name}"), payload.clone());
        srv.route("/SHA256SUMS.txt", format!("{good_sha}  {asset_name}\n").into_bytes());
        srv.route("/BADSUMS.txt", format!("{bad_sha}  {asset_name}\n").into_bytes());
        let latest_json = serde_json::json!({
            "tag_name": "v0.9.1",
            "draft": false,
            "html_url": format!("{base_url}/releases/v0.9.1"),
            "body": "Bug fixes",
            "assets": [
                {
                    "name": asset_name,
                    "browser_download_url": format!("{base_url}/{asset_name}"),
                    "size": payload.len()
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base_url}/SHA256SUMS.txt"),
                    "size": 100
                }
            ]
        });
        srv.route("/latest.json", latest_json.to_string().into_bytes());

        let latest_url = format!("{base_url}/latest.json");
        let info = check_release_from(&latest_url, "0.9.0", InstallKind::WindowsMsi, "x64", true).expect("check succeeds").expect("update available");
        assert_eq!(info.latest_version, "0.9.1");
        assert_eq!(info.asset_name.as_deref(), Some(asset_name));
        assert!(info.sha256sums_url.is_some());

        // Same version -> UpToDate (None)
        assert!(check_release_from(&latest_url, "0.9.1", InstallKind::WindowsMsi, "x64", true).unwrap().is_none());

        // Missing SHA256SUMS.txt MUST be refused.
        let tmp_dir = std::env::temp_dir().join(format!("duylong-updater-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let mut no_sums_info = info.clone();
        no_sums_info.sha256sums_url = None;
        let missing_err = download_and_verify(&no_sums_info, &tmp_dir.join("nosums"), true, |_, _| {}).unwrap_err();
        assert!(missing_err.contains("SHA256SUMS.txt"), "{missing_err}");

        // Good download + SHA-256 verification succeeds.
        let mut saw_progress = false;
        let (saved, verified_sha) = download_and_verify(&info, &tmp_dir, true, |dl, _| {
            if dl > 0 {
                saw_progress = true;
            }
        })
        .expect("verified download");
        assert!(saw_progress);
        assert_eq!(verified_sha, good_sha);
        assert_eq!(fs::read(&saved).unwrap(), payload);
        assert!(!tmp_dir.join(&part_name).exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&tmp_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "update cache directory must be private (0o700)");
        }

        // Tampering with downloaded file before execute_install is caught by pre-install SHA-256 re-verification!
        fs::write(&saved, b"tampered-after-download").unwrap();
        let tamper_err = execute_install(&info, &saved, &verified_sha).unwrap_err();
        assert!(tamper_err.contains("pre-install SHA-256 verification failed"), "{tamper_err}");

        // Checksum mismatch rejects AND deletes `.part.<pid>`.
        let mut bad_info = info.clone();
        bad_info.sha256sums_url = Some(format!("{base_url}/BADSUMS.txt"));
        let bad_dir = tmp_dir.join("bad");
        let err = download_and_verify(&bad_info, &bad_dir, true, |_, _| {}).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!bad_dir.join(&part_name).exists(), ".part.<pid> file must be deleted on mismatch");
        assert!(!bad_dir.join(asset_name).exists(), "final asset must not exist on mismatch");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn windows_portable_script_supports_renamed_executables_and_rollback() {
        assert!(validate_portable_exe_name("deckcraft.exe").is_ok());
        assert!(validate_portable_exe_name("Duy Long Powerpoint.exe").is_ok());
        assert!(validate_portable_exe_name("Duy Long Powerpoint [Portable].exe").is_ok());
        for bad in [
            "",
            "   ",
            ".",
            " . ",
            "..",
            "../evil.exe",
            "sub/app.exe",
            "sub\\app.exe",
            "C:evil.exe",
            "app.exe:ads",
            "bad\0.exe",
            "bad\n.exe",
            "bad\x7f.exe",
            "bad\u{0085}.exe",
        ] {
            assert!(validate_portable_exe_name(bad).is_err(), "expected `{bad:?}` to be rejected");
        }

        let script = windows_portable_script();
        assert!(script.contains("$ErrorActionPreference = 'Stop'"));
        assert!(script.contains("[int]$WaitPid"));
        assert!(script.contains("[string]$ZipPath"));
        assert!(script.contains("[string]$InstallDir"));
        assert!(script.contains("[string]$ExeName"));
        assert!(script.contains("Start-Sleep -Milliseconds 400"));

        // Must search canonical deckcraft.exe first, then fall back to $ExeName.
        let canonical_lookup = script.find("$_.Name -ieq 'deckcraft.exe'").expect("canonical deckcraft.exe lookup");
        let fallback_lookup = script.find("$_.Name -ieq $ExeName").expect("fallback $ExeName lookup");
        assert!(canonical_lookup < fallback_lookup, "canonical deckcraft.exe lookup must precede $ExeName fallback");

        // Must copy the updated GUI binary into Join-Path $InstallDir $ExeName (preserving renamed exe).
        assert!(script.contains("Join-Path $InstallDir $ExeName"));
        assert!(script.contains("Start-Process -FilePath $targetExe"));

        // Must handle canonical and renamed CLI candidates.
        assert!(script.contains("Join-Path $srcDir 'deckcraft-cli.exe'"));
        assert!(script.contains("[IO.Path]::GetFileNameWithoutExtension($ExeName)"));
        assert!(script.contains("\"$stem CLI.exe\""));
        assert!(script.contains("\"$stem-cli.exe\""));
        assert!(script.contains("\"${stem}cli.exe\""));
        assert!(script.contains("'deckcraft-cli.exe'"));
        assert!(script.contains("$_.Extension -ine '.exe'"));

        // Must use -LiteralPath on file cmdlets and never wildcard -Path.
        assert!(script.contains("Expand-Archive -LiteralPath $ZipPath"));
        assert!(script.contains("Get-ChildItem -LiteralPath $stage -Recurse -File"));
        assert!(script.contains("Test-Path -LiteralPath"));
        assert!(script.contains("Move-Item -LiteralPath"));
        assert!(script.contains("Copy-Item -LiteralPath"));
        assert!(script.contains("Remove-Item -LiteralPath"));
        assert!(!script.contains(" -Path "), "script must avoid wildcard -Path parameter");

        // Must back up to .bak with transient-lock retry and restore/clean on rollback.
        assert!(script.contains("$($op.Dst).bak"));
        assert!(script.contains("Start-Sleep -Milliseconds 300"));
        assert!(script.contains("$backedUp"));
        assert!(script.contains("$created"));
        assert!(script.contains("Remove-Item -LiteralPath $dst -Force -ErrorAction SilentlyContinue"));
        assert!(script.contains("Move-Item -LiteralPath $bak -Destination $dst -Force"));
        assert!(script.contains("Remove-Item -LiteralPath $ZipPath"));
        assert!(script.contains("Remove-Item -LiteralPath $PSCommandPath"));
    }
}
