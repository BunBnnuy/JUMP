//! Permission profiles and saved-flow integrity for CodeMode.
//!
//! The permission profile comes exclusively from the trusted launcher
//! environment (`JUMP_PROFILE` and optional `JUMP_ALLOWED_OPS`). Client metadata
//! such as MCP `clientInfo` is never consulted here.
//!
//! Saved flows are verified against a locally recorded SHA-256 digest before
//! their contents are returned. External edits are rejected unless the
//! operator explicitly approves the resulting digest through the configured
//! approval environment variable.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

const PROFILE_ENV: &str = "JUMP_PROFILE";
const ALLOWED_OPS_ENV: &str = "JUMP_ALLOWED_OPS";
const APPROVAL_DIGEST_ENV: &str = "JUMP_FLOW_APPROVED_DIGEST";
const APPROVAL_DIGESTS_ENV: &str = "JUMP_FLOW_APPROVED_DIGESTS";

/// Maximum accepted flow size in bytes.
pub(crate) const MAX_FLOW_BYTES: u64 = 256 * 1024;
/// Maximum accepted trust-record size in bytes.
const MAX_TRUST_BYTES: u64 = 4 * 1024;
/// Windows `FILE_FLAG_OPEN_REPARSE_POINT`: open a reparse point itself instead of its target.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Observe,
    Supervised,
    Autonomous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    /// Inspection and read-only operations.
    Observe,
    /// Ordinary desktop interaction operations.
    Interactive,
    /// High-impact operations requiring autonomous mode or an explicit launcher grant.
    High,
}

const OBSERVE_OPS: &[&str] = &[
    "help",
    "log",
    "screenshot",
    "windows",
    "state",
    "monitors",
    "apps",
    "wait",
    "waitForWindow",
    "mark",
    "waitForChange",
    "uia.tree",
    "uia.query",
    "uia.fill",
    "flows.list",
    "flows.read",
];

const INTERACTIVE_OPS: &[&str] = &[
    "click",
    "move",
    "drag",
    "scroll",
    "press",
    "keyDown",
    "keyUp",
    "type",
    "focus",
    "uia.click",
    "uia.invoke",
    "uia.setValue",
];

const HIGH_RISK_OPS: &[&str] = &[
    "launch",
    "clipboard.read",
    "clipboard.write",
    "flows.save",
    "flows.remove",
];

fn op_tier(op: &str) -> Option<Tier> {
    if OBSERVE_OPS.contains(&op) {
        Some(Tier::Observe)
    } else if INTERACTIVE_OPS.contains(&op) {
        Some(Tier::Interactive)
    } else if HIGH_RISK_OPS.contains(&op) {
        Some(Tier::High)
    } else {
        None
    }
}

/// Permission policy derived from the trusted launcher environment.
#[derive(Debug, Clone)]
pub struct Policy {
    profile: Profile,
    /// Present only when `JUMP_ALLOWED_OPS` is configured as a non-empty list.
    allowed_ops: Option<BTreeSet<String>>,
    /// Configuration errors fail closed for every operation.
    config_error: Option<String>,
}

impl Policy {
    /// Reads the permission profile from the trusted launcher environment.
    ///
    /// Missing or empty `JUMP_PROFILE` defaults to `observe`. Invalid values
    /// or invalid allowlist entries make every check fail closed.
    pub fn from_env() -> Self {
        let profile_raw = match optional_env_string(PROFILE_ENV) {
            Ok(value) => value,
            Err(err) => {
                return Self {
                    profile: Profile::Observe,
                    allowed_ops: None,
                    config_error: Some(err),
                };
            }
        };
        let allowed_raw = match optional_env_string(ALLOWED_OPS_ENV) {
            Ok(value) => value,
            Err(err) => {
                return Self {
                    profile: Profile::Observe,
                    allowed_ops: None,
                    config_error: Some(err),
                };
            }
        };
        from_parts(profile_raw.as_deref(), allowed_raw.as_deref())
    }

    /// Checks whether `op` with its JSON arguments is permitted by this policy.
    ///
    /// `op` must be one of the actual native dispatch names (including `log`).
    pub fn check(&self, op: &str, args: &Value) -> Result<(), String> {
        if let Some(err) = &self.config_error {
            return Err(format!("JUMP policy configuration error: {err}"));
        }

        let tier = op_tier(op).ok_or_else(|| {
            format!("operation {op:?} is not permitted by JUMP policy (unknown operation)")
        })?;

        let permitted = match (&self.profile, &self.allowed_ops) {
            (Profile::Observe, None) => tier == Tier::Observe,
            (Profile::Observe, Some(allowed)) => tier == Tier::Observe && allowed.contains(op),
            (Profile::Supervised, None) => tier != Tier::High,
            (Profile::Supervised, Some(allowed)) => {
                // In supervised mode the loader allowlist is both the restriction
                // and the only trusted grant channel for high-impact operations.
                allowed.contains(op)
            }
            (Profile::Autonomous, None) => true,
            (Profile::Autonomous, Some(allowed)) => allowed.contains(op),
        };

        if !permitted {
            let profile = profile_name(self.profile);
            return Err(format!(
                "operation {op:?} is not permitted by JUMP policy (profile: {profile})"
            ));
        }

        if op == "flows.save" {
            if let Some(code) = args.get("code").and_then(Value::as_str) {
                if code.len() as u64 > MAX_FLOW_BYTES {
                    return Err(format!(
                        "flow code too large ({} bytes; limit {} bytes)",
                        code.len(),
                        MAX_FLOW_BYTES
                    ));
                }
            }
        }

        if op.starts_with("flows.") {
            ensure_not_elevated(&format!("run {op}"))?;
        }

        Ok(())
    }
}

fn profile_name(profile: Profile) -> &'static str {
    match profile {
        Profile::Observe => "observe",
        Profile::Supervised => "supervised",
        Profile::Autonomous => "autonomous",
    }
}

fn optional_env_string(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("{name} is not valid Unicode; refusing to guess a policy"))
        }
    }
}

fn from_parts(profile_raw: Option<&str>, allowed_raw: Option<&str>) -> Policy {
    let profile = parse_profile(profile_raw);
    let allowed = parse_allowed(allowed_raw);
    match (profile, allowed) {
        (Ok(profile), Ok(allowed_ops)) => Policy {
            profile,
            allowed_ops,
            config_error: None,
        },
        (p, a) => {
            let mut errors = Vec::new();
            let profile = match p {
                Ok(value) => value,
                Err(err) => {
                    errors.push(err);
                    Profile::Observe
                }
            };
            let allowed_ops = match a {
                Ok(value) => value,
                Err(err) => {
                    errors.push(err);
                    None
                }
            };
            Policy {
                profile,
                allowed_ops,
                config_error: Some(errors.join("; ")),
            }
        }
    }
}

fn parse_profile(raw: Option<&str>) -> Result<Profile, String> {
    let value = raw.map(str::trim).filter(|s| !s.is_empty());
    match value {
        None => Ok(Profile::Observe),
        Some(v) if v.eq_ignore_ascii_case("observe") => Ok(Profile::Observe),
        Some(v) if v.eq_ignore_ascii_case("supervised") => Ok(Profile::Supervised),
        Some(v) if v.eq_ignore_ascii_case("autonomous") => Ok(Profile::Autonomous),
        Some(other) => Err(format!(
            "invalid {PROFILE_ENV} value {other:?}: expected observe, supervised, or autonomous"
        )),
    }
}

fn parse_allowed(raw: Option<&str>) -> Result<Option<BTreeSet<String>>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut set = BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if op_tier(token).is_none() {
            return Err(format!(
                "invalid {ALLOWED_OPS_ENV} entry {token:?}: unknown operation"
            ));
        }
        set.insert(token.to_string());
    }
    if set.is_empty() {
        Ok(None)
    } else {
        Ok(Some(set))
    }
}

// ---------------------------------------------------------------------------
// Process elevation
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod elevation {
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;

    #[repr(C)]
    struct TokenElevation {
        token_is_elevated: u32,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(
            process_handle: Handle,
            desired_access: u32,
            token_handle: *mut Handle,
        ) -> i32;
        fn GetTokenInformation(
            token_handle: Handle,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(object: Handle) -> i32;
    }

    const TOKEN_QUERY: u32 = 0x0008;
    // TOKEN_INFORMATION_CLASS::TokenElevation
    const TOKEN_ELEVATION_CLASS: u32 = 20;

    pub(super) fn is_elevated() -> Result<bool, String> {
        unsafe {
            let mut token: Handle = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(format!(
                    "OpenProcessToken failed ({})",
                    std::io::Error::last_os_error()
                ));
            }
            let mut elevation = TokenElevation {
                token_is_elevated: 0,
            };
            let mut returned: u32 = 0;
            let info_size = std::mem::size_of::<TokenElevation>() as u32;
            let ok = GetTokenInformation(
                token,
                TOKEN_ELEVATION_CLASS,
                (&mut elevation as *mut TokenElevation).cast::<c_void>(),
                info_size,
                &mut returned,
            );
            let last_err = std::io::Error::last_os_error();
            CloseHandle(token);
            if ok == 0 {
                return Err(format!("GetTokenInformation failed ({last_err})"));
            }
            if returned < info_size {
                return Err("GetTokenInformation returned truncated elevation data".to_string());
            }
            Ok(elevation.token_is_elevated != 0)
        }
    }
}

#[cfg(windows)]
fn process_is_elevated() -> Result<bool, String> {
    elevation::is_elevated()
}

#[cfg(not(windows))]
fn process_is_elevated() -> Result<bool, String> {
    Ok(false)
}

fn ensure_not_elevated(action: &str) -> Result<(), String> {
    match process_is_elevated() {
        Ok(false) => Ok(()),
        Ok(true) => Err(format!(
            "refusing to {action}: JUMP is running elevated and flow files could be modified by lower-integrity processes"
        )),
        Err(err) => Err(format!(
            "refusing to {action}: process elevation could not be verified ({err})"
        )),
    }
}

// ---------------------------------------------------------------------------
// Flow path safety and integrity
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn is_reparse(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink()
        || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

fn absolute_for_check(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory for flow path check: {e}"))?;
        Ok(cwd.join(path))
    }
}

fn reject_reparse_chain(path: &Path) -> Result<(), String> {
    let absolute = absolute_for_check(path)?;
    for ancestor in absolute.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                if is_reparse(&meta) {
                    return Err(format!(
                        "refusing flow path with a reparse point or symlink: {}",
                        ancestor.display()
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "cannot inspect flow path component {}: {err}",
                    ancestor.display()
                ));
            }
        }
    }
    Ok(())
}

fn validate_flow_path(path: &Path) -> Result<(PathBuf, PathBuf), String> {
    if path.as_os_str().is_empty() {
        return Err("flow path is empty".to_string());
    }
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(format!(
                "flow path must not contain '..': {}",
                path.display()
            ));
        }
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("flow path has no file name: {}", path.display()))?;
    let file_name_str = file_name
        .to_str()
        .ok_or_else(|| format!("flow file name is not valid UTF-8: {}", path.display()))?;
    if file_name_str == "." || file_name_str == ".." {
        return Err(format!("invalid flow file name: {file_name_str:?}"));
    }
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut trust_name = OsString::from(file_name_str);
    trust_name.push(".trust");
    let trust_path = parent.join(trust_name);
    Ok((path.to_path_buf(), trust_path))
}

fn open_read_no_follow(path: &Path) -> Result<Option<File>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    match options.open(path) {
        Ok(file) => {
            let meta = file
                .metadata()
                .map_err(|e| format!("inspect {}: {e}", path.display()))?;
            if is_reparse(&meta) {
                return Err(format!(
                    "refusing to read reparse point or symlink: {}",
                    path.display()
                ));
            }
            if !meta.is_file() {
                return Err(format!(
                    "flow path is not a regular file: {}",
                    path.display()
                ));
            }
            Ok(Some(file))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("open {}: {err}", path.display())),
    }
}

fn normalize_digest(raw: &str) -> Option<String> {
    let value = raw.trim();
    let value = value
        .strip_prefix("sha256:")
        .or_else(|| value.strip_prefix("SHA256:"))
        .unwrap_or(value);
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

fn approved_digests() -> Result<BTreeSet<String>, String> {
    let mut approved = BTreeSet::new();
    for env_name in [APPROVAL_DIGEST_ENV, APPROVAL_DIGESTS_ENV] {
        let Some(raw) = optional_env_string(env_name)? else {
            continue;
        };
        for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let digest = normalize_digest(token).ok_or_else(|| {
                format!(
                    "invalid digest in {env_name}: expected 64 hex characters (SHA-256), optionally prefixed with sha256:"
                )
            })?;
            approved.insert(digest);
        }
    }
    Ok(approved)
}

fn read_trust_digest(trust_path: &Path) -> Result<Option<String>, String> {
    let Some(mut file) = open_read_no_follow(trust_path)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("inspect {}: {e}", trust_path.display()))?;
    if meta.len() > MAX_TRUST_BYTES {
        return Err(format!(
            "flow trust record too large ({} bytes; limit {} bytes): {}",
            meta.len(),
            MAX_TRUST_BYTES,
            trust_path.display()
        ));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_TRUST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read {}: {e}", trust_path.display()))?;
    if bytes.len() as u64 > MAX_TRUST_BYTES {
        return Err(format!(
            "flow trust record too large: {}",
            trust_path.display()
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
        format!(
            "invalid flow trust record {}: {e}",
            trust_path.display()
        )
    })?;
    if value.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(format!(
            "unsupported flow trust record version: {}",
            trust_path.display()
        ));
    }
    if value.get("algorithm").and_then(Value::as_str) != Some("sha256") {
        return Err(format!(
            "unsupported flow trust record algorithm: {}",
            trust_path.display()
        ));
    }
    let raw_digest = value
        .get("digest")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("flow trust record is missing a digest: {}", trust_path.display()))?;
    let digest = normalize_digest(raw_digest).ok_or_else(|| {
        format!(
            "flow trust record has an invalid digest: {}",
            trust_path.display()
        )
    })?;
    Ok(Some(digest))
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("path has no file name: {}", path.display()))?;
    let mut temp_name = OsString::from(".jump-tmp-");
    temp_name.push(std::process::id().to_string());
    temp_name.push("-");
    temp_name.push(TEMP_COUNTER.fetch_add(1, Ordering::Relaxed).to_string());
    temp_name.push("-");
    temp_name.push(file_name);
    let temp_path = parent.join(temp_name);

    let write_result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|e| format!("create temporary flow file {}: {e}", temp_path.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write temporary flow file {}: {e}", temp_path.display()))?;
        file.sync_all()
            .map_err(|e| format!("sync temporary flow file {}: {e}", temp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = reject_reparse_chain(path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!("replace {}: {err}", path.display()));
    }
    Ok(())
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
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
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let offset = i * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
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

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];

        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = String::with_capacity(64);
    for word in state {
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

/// Reads a saved flow after verifying its size, path safety, and integrity.
///
/// The returned contents are trusted only when their SHA-256 digest matches
/// the locally recorded trust record or an operator-approved digest from
/// `JUMP_FLOW_APPROVED_DIGEST` / `JUMP_FLOW_APPROVED_DIGESTS`.
pub fn read_flow(path: &Path) -> Result<String, String> {
    ensure_not_elevated("read flow")?;
    let (flow_path, trust_path) = validate_flow_path(path)?;
    reject_reparse_chain(&flow_path)?;

    let meta = match std::fs::symlink_metadata(&flow_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(format!("flow file not found: {}", flow_path.display()));
        }
        Err(err) => {
            return Err(format!("inspect flow file {}: {err}", flow_path.display()));
        }
    };
    if is_reparse(&meta) {
        return Err(format!(
            "refusing to read reparse point or symlink: {}",
            flow_path.display()
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "flow path is not a regular file: {}",
            flow_path.display()
        ));
    }
    if meta.len() > MAX_FLOW_BYTES {
        return Err(format!(
            "flow file too large ({} bytes; limit {} bytes): {}",
            meta.len(),
            MAX_FLOW_BYTES,
            flow_path.display()
        ));
    }

    let mut file = open_read_no_follow(&flow_path)?
        .ok_or_else(|| format!("flow file not found: {}", flow_path.display()))?;
    let handle_meta = file
        .metadata()
        .map_err(|e| format!("inspect flow file {}: {e}", flow_path.display()))?;
    if handle_meta.len() > MAX_FLOW_BYTES {
        return Err(format!(
            "flow file too large ({} bytes; limit {} bytes): {}",
            handle_meta.len(),
            MAX_FLOW_BYTES,
            flow_path.display()
        ));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_FLOW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read flow file {}: {e}", flow_path.display()))?;
    if bytes.len() as u64 > MAX_FLOW_BYTES {
        return Err(format!(
            "flow file too large (limit {} bytes): {}",
            MAX_FLOW_BYTES,
            flow_path.display()
        ));
    }

    let digest = sha256_hex(&bytes);
    let code = String::from_utf8(bytes)
        .map_err(|_| format!("flow file is not valid UTF-8: {}", flow_path.display()))?;

    let approved = approved_digests()?;
    if approved.contains(&digest) {
        return Ok(code);
    }

    reject_reparse_chain(&trust_path)?;
    match read_trust_digest(&trust_path)? {
        Some(trusted) if trusted == digest => Ok(code),
        Some(trusted) => Err(format!(
            "flow integrity check failed for {}: digest {digest} does not match trusted digest {trusted}; external edits require explicit operator approval (set {APPROVAL_DIGEST_ENV} to {digest})",
            flow_path.display()
        )),
        None => Err(format!(
            "flow file is not trusted: {} has no local trust record; explicit operator approval is required (set {APPROVAL_DIGEST_ENV} to {digest})",
            flow_path.display()
        )),
    }
}

/// Writes a saved flow and records its SHA-256 digest as locally trusted.
pub fn save_flow(path: &Path, code: &str) -> Result<(), String> {
    ensure_not_elevated("save flow")?;
    let (flow_path, trust_path) = validate_flow_path(path)?;
    let bytes = code.as_bytes();
    if bytes.len() as u64 > MAX_FLOW_BYTES {
        return Err(format!(
            "flow code too large ({} bytes; limit {} bytes)",
            bytes.len(),
            MAX_FLOW_BYTES
        ));
    }

    reject_reparse_chain(&flow_path)?;
    let parent = match flow_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("create flow directory {}: {e}", parent.display()))?;
    reject_reparse_chain(&flow_path)?;
    reject_reparse_chain(&trust_path)?;

    match std::fs::symlink_metadata(&flow_path) {
        Ok(meta) => {
            if is_reparse(&meta) {
                return Err(format!(
                    "refusing to overwrite reparse point or symlink: {}",
                    flow_path.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!(
                    "flow path is a directory: {}",
                    flow_path.display()
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("inspect flow file {}: {err}", flow_path.display()));
        }
    }

    atomic_write_bytes(&flow_path, bytes)?;

    let digest = sha256_hex(bytes);
    let record = serde_json::json!({
        "version": 1,
        "algorithm": "sha256",
        "digest": digest,
        "provenance": "local-save",
    });
    let record_bytes = record.to_string().into_bytes();
    if let Err(err) = atomic_write_bytes(&trust_path, &record_bytes) {
        return Err(format!(
            "flow was written but its trust record could not be saved: {err}"
        ));
    }
    Ok(())
}

/// Removes a saved flow file together with its local trust record.
///
/// Missing files or trust records are treated as already removed.
pub fn forget_flow(path: &Path) -> Result<(), String> {
    ensure_not_elevated("forget flow")?;
    let (flow_path, trust_path) = validate_flow_path(path)?;
    reject_reparse_chain(&flow_path)?;
    reject_reparse_chain(&trust_path)?;

    for (target, label) in [(&flow_path, "flow file"), (&trust_path, "flow trust record")] {
        match std::fs::symlink_metadata(target) {
            Ok(meta) => {
                if is_reparse(&meta) {
                    return Err(format!(
                        "refusing to remove reparse point or symlink {label}: {}",
                        target.display()
                    ));
                }
                if !meta.is_file() {
                    return Err(format!(
                        "{label} is not a regular file: {}",
                        target.display()
                    ));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!("inspect {label} {}: {err}", target.display()));
            }
        }
    }

    let mut first_error = None;
    for target in [&flow_path, &trust_path] {
        match std::fs::remove_file(target) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(format!("remove {}: {err}", target.display()));
                }
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvGuard {
        fn remove(key: &'static str) -> Self {
            let old = std::env::var_os(key);
            unsafe { std::env::remove_var(key) };
            Self { key, old }
        }

        fn set(key: &'static str, value: &str) -> Self {
            let old = std::env::var_os(key);
            unsafe { std::env::set_var(key, value) };
            Self { key, old }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.old {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn flow_path_for_test() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "jump_policy_test_{}_{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let path = dir.join("sample.js");
        (dir, path)
    }

    fn skip_if_elevated() -> bool {
        match process_is_elevated() {
            Ok(false) => false,
            _ => {
                eprintln!("skipping flow test: process is elevated or elevation is unknown");
                true
            }
        }
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn every_native_dispatch_operation_is_classified() {
        let ops = [
            "help",
            "log",
            "screenshot",
            "click",
            "move",
            "drag",
            "scroll",
            "press",
            "keyDown",
            "keyUp",
            "type",
            "windows",
            "focus",
            "launch",
            "waitForWindow",
            "uia.tree",
            "uia.query",
            "uia.fill",
            "flows.list",
            "flows.read",
            "flows.save",
            "flows.remove",
            "uia.click",
            "uia.invoke",
            "uia.setValue",
            "mark",
            "waitForChange",
            "wait",
            "state",
            "monitors",
            "apps",
            "clipboard.read",
            "clipboard.write",
        ];
        assert_eq!(ops.len(), 33);
        for op in ops {
            assert!(op_tier(op).is_some(), "unclassified op: {op}");
        }
        assert!(op_tier("unknown.operation").is_none());
    }

    #[test]
    fn default_profile_is_observe_and_denies_actions() {
        let policy = from_parts(None, None);
        assert!(policy.check("help", &Value::Null).is_ok());
        assert!(policy.check("state", &Value::Null).is_ok());
        assert!(policy.check("screenshot", &Value::Null).is_ok());
        assert!(policy.check("click", &Value::Null).is_err());
        assert!(policy.check("type", &Value::Null).is_err());
        assert!(policy.check("launch", &Value::Null).is_err());
        assert!(policy.check("clipboard.read", &Value::Null).is_err());
        assert!(policy.check("flows.save", &Value::Null).is_err());
        assert!(policy.check("unknown.operation", &Value::Null).is_err());
    }

    #[test]
    fn supervised_uses_trusted_launcher_grants() {
        let policy = from_parts(Some("supervised"), None);
        assert!(policy.check("click", &Value::Null).is_ok());
        assert!(policy.check("type", &Value::Null).is_ok());
        assert!(policy.check("launch", &Value::Null).is_err());
        assert!(policy.check("clipboard.read", &Value::Null).is_err());

        let granted = from_parts(Some("SUPERVISED"), Some("launch, help"));
        assert!(granted.check("launch", &Value::Null).is_ok());
        assert!(granted.check("help", &Value::Null).is_ok());
        assert!(granted.check("click", &Value::Null).is_err());
        assert!(granted.check("state", &Value::Null).is_err());
    }

    #[test]
    fn observe_allowlist_cannot_grant_actions() {
        let policy = from_parts(Some("observe"), Some("launch,help"));
        assert!(policy.check("help", &Value::Null).is_ok());
        assert!(policy.check("launch", &Value::Null).is_err());
        assert!(policy.check("state", &Value::Null).is_err());
    }

    #[test]
    fn autonomous_allows_all_unless_restricted() {
        let policy = from_parts(Some("autonomous"), None);
        assert!(policy.check("launch", &Value::Null).is_ok());
        assert!(policy.check("clipboard.read", &Value::Null).is_ok());
        assert!(policy.check("clipboard.write", &Value::Null).is_ok());
        assert!(policy.check("type", &Value::Null).is_ok());

        let restricted = from_parts(Some("autonomous"), Some("help click"));
        assert!(restricted.check("help", &Value::Null).is_ok());
        assert!(restricted.check("click", &Value::Null).is_ok());
        assert!(restricted.check("type", &Value::Null).is_err());
    }

    #[test]
    fn invalid_configuration_fails_closed() {
        assert!(
            from_parts(Some("admin"), None)
                .check("help", &Value::Null)
                .is_err()
        );
        assert!(
            from_parts(None, Some("click,not_an_op"))
                .check("click", &Value::Null)
                .is_err()
        );
    }

    #[test]
    fn flow_roundtrip_detects_external_edit_and_forgets_trust() {
        if skip_if_elevated() {
            return;
        }
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _a = EnvGuard::remove(APPROVAL_DIGEST_ENV);
        let _b = EnvGuard::remove(APPROVAL_DIGESTS_ENV);
        let (dir, path) = flow_path_for_test();
        let code = "return 1 + 1;\n";
        assert!(save_flow(&path, code).is_ok());
        assert_eq!(read_flow(&path).expect("trusted flow"), code);

        std::fs::write(&path, "return 666;\n").expect("external edit");
        assert!(read_flow(&path).is_err());

        assert!(forget_flow(&path).is_ok());
        assert!(!path.exists());
        let trust_path = dir.join("sample.js.trust");
        assert!(!trust_path.exists());
        assert!(read_flow(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flow_requires_trust_or_operator_approved_digest() {
        if skip_if_elevated() {
            return;
        }
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _a = EnvGuard::remove(APPROVAL_DIGEST_ENV);
        let _b = EnvGuard::remove(APPROVAL_DIGESTS_ENV);
        let (dir, path) = flow_path_for_test();

        std::fs::write(&path, "return 'planted';\n").expect("planted flow");
        assert!(read_flow(&path).is_err());
        assert!(save_flow(&path, "return 1;\n").is_ok());
        assert_eq!(read_flow(&path).expect("trusted flow"), "return 1;\n");

        let edited = "return 2;\n";
        std::fs::write(&path, edited).expect("external edit");
        assert!(read_flow(&path).is_err());
        let digest = sha256_hex(edited.as_bytes());
        {
            let _approval = EnvGuard::set(APPROVAL_DIGEST_ENV, &digest);
            assert_eq!(read_flow(&path).expect("approved digest"), edited);
        }
        assert!(read_flow(&path).is_err());

        let _bad = EnvGuard::set(APPROVAL_DIGESTS_ENV, "not-a-digest");
        assert!(read_flow(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flow_rejects_oversize_parent_dir_and_missing_forget_is_ok() {
        if skip_if_elevated() {
            return;
        }
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _a = EnvGuard::remove(APPROVAL_DIGEST_ENV);
        let _b = EnvGuard::remove(APPROVAL_DIGESTS_ENV);
        let (dir, path) = flow_path_for_test();

        let oversized = "a".repeat((MAX_FLOW_BYTES as usize) + 1);
        assert!(save_flow(&path, &oversized).is_err());
        std::fs::write(&path, &oversized).expect("write oversized flow");
        assert!(read_flow(&path).is_err());

        let traversal = dir.join("..").join("escape.js");
        assert!(save_flow(&traversal, "return 1;").is_err());
        assert!(read_flow(&traversal).is_err());
        assert!(forget_flow(&traversal).is_err());

        assert!(forget_flow(&path).is_ok());
        assert!(forget_flow(&path).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
