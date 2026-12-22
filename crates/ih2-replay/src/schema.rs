//! Episode JSONL/JSON schema, loading, secret redaction, and deterministic
//! synthetic terminal-agent RL corpus generation.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Current episode corpus schema version.
pub const EPISODE_SCHEMA_VERSION: u32 = 1;

/// Supported sandbox API dialects for recording and replaying episodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ApiDialect {
    /// Daytona 0.x API (`/api/sandbox`, `/api/toolbox/{id}/...`).
    DaytonaV0,
    /// Daytona 2.x API (`/api/v2/sandboxes`, `/api/v2/toolbox/{id}/...`).
    DaytonaV2,
    /// E2B / IronHypervisor native REST API (`/sandboxes`, `/sandboxes/{id}/exec`).
    E2b,
}

impl ApiDialect {
    /// Canonical lowercase label for reports and JSONL metadata.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DaytonaV0 => "daytona-v0",
            Self::DaytonaV2 => "daytona-v2",
            Self::E2b => "e2b",
        }
    }
}

/// Parameters describing how an episode's sandbox is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// Template or image name (`snapshot` in 0.x, `image` in 2.x, `templateID` in E2B).
    #[serde(default = "default_template")]
    pub template: String,
    /// Requested vCPU / core count.
    #[serde(default = "default_cpus")]
    pub cpus: u32,
    /// Requested memory in MiB.
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u32,
    /// Sandbox lifetime timeout in seconds (0 = backend default).
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// Sandbox labels / metadata.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// Environment variables injected at create time (redacted on record).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

fn default_template() -> String {
    "base".to_string()
}

fn default_cpus() -> u32 {
    1
}

fn default_memory_mb() -> u32 {
    512
}

fn default_timeout_secs() -> u64 {
    300
}

impl Default for SandboxSpec {
    fn default() -> Self {
        Self {
            template: default_template(),
            cpus: default_cpus(),
            memory_mb: default_memory_mb(),
            timeout_secs: default_timeout_secs(),
            labels: BTreeMap::new(),
            env: BTreeMap::new(),
        }
    }
}

/// One action performed inside a sandbox during an episode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// Run a shell command (one-off or inside a named persistent session).
    Exec {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Create a persistent shell session.
    SessionCreate {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Delete a persistent shell session.
    SessionDelete { session_id: String },
    /// Upload a file into the sandbox.
    FileUpload {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_base64: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_utf8: Option<String>,
    },
    /// Download a file from the sandbox.
    FileDownload {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    /// Stop / pause the sandbox.
    Stop,
    /// Start / resume a stopped / paused sandbox.
    Start,
}

impl StepKind {
    /// Short phase label used in error breakdowns and reports.
    pub fn phase_name(&self) -> &'static str {
        match self {
            Self::Exec { .. } => "exec",
            Self::SessionCreate { .. } | Self::SessionDelete { .. } => "session",
            Self::FileUpload { .. } | Self::FileDownload { .. } => "file",
            Self::Stop => "stop",
            Self::Start => "start",
        }
    }
}

/// One timestamped step within an [`Episode`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// 1-based step index inside the episode.
    pub seq: u32,
    /// Inter-step think/wait delay observed before issuing this step.
    #[serde(default)]
    pub delay_ms: u64,
    /// Action payload.
    #[serde(flatten)]
    pub kind: StepKind,
    /// Exit code observed when recording (for fidelity comparison on replay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_exit_code: Option<i32>,
    /// Round-trip duration in milliseconds observed when recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_duration_ms: Option<f64>,
}

/// Complete recorded sandbox episode that can be replayed without an LLM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    /// Format version (must equal [`EPISODE_SCHEMA_VERSION`]).
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Unique identifier for this episode within its corpus.
    pub episode_id: String,
    /// RFC 3339 recording timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    /// API dialect observed while recording.
    #[serde(default = "default_source_api")]
    pub source_api: ApiDialect,
    /// Sandbox creation specification.
    #[serde(default)]
    pub sandbox: SandboxSpec,
    /// Ordered steps executed between create and delete.
    #[serde(default)]
    pub steps: Vec<Step>,
}

fn default_schema_version() -> u32 {
    EPISODE_SCHEMA_VERSION
}

fn default_source_api() -> ApiDialect {
    ApiDialect::DaytonaV0
}

impl Episode {
    /// Validate basic schema invariants before replaying or saving.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != EPISODE_SCHEMA_VERSION {
            bail!(
                "episode {}: unsupported schema_version {} (expected {})",
                self.episode_id,
                self.schema_version,
                EPISODE_SCHEMA_VERSION
            );
        }
        if self.episode_id.trim().is_empty() {
            bail!("episode_id must not be empty");
        }
        if self.sandbox.cpus == 0 {
            bail!("episode {}: sandbox.cpus must be >= 1", self.episode_id);
        }
        if self.sandbox.memory_mb == 0 {
            bail!(
                "episode {}: sandbox.memory_mb must be >= 1",
                self.episode_id
            );
        }
        for step in &self.steps {
            if let StepKind::FileUpload {
                path,
                content_base64,
                content_utf8,
            } = &step.kind
            {
                if path.trim().is_empty() {
                    bail!(
                        "episode {} step {}: file_upload path must not be empty",
                        self.episode_id,
                        step.seq
                    );
                }
                if let Some(b64) = content_base64 {
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .with_context(|| {
                            format!(
                                "episode {} step {}: invalid content_base64",
                                self.episode_id, step.seq
                            )
                        })?;
                } else if content_utf8.is_none() {
                    bail!(
                        "episode {} step {}: file_upload requires content_base64 or content_utf8",
                        self.episode_id,
                        step.seq
                    );
                }
            }
        }
        Ok(())
    }
}

/// Resolve upload bytes from a [`StepKind::FileUpload`].
pub fn decode_upload_bytes(
    content_base64: Option<&str>,
    content_utf8: Option<&str>,
) -> Result<Vec<u8>> {
    if let Some(b64) = content_base64 {
        return base64::engine::general_purpose::STANDARD
            .decode(b64)
            .context("invalid base64 in file_upload");
    }
    if let Some(text) = content_utf8 {
        return Ok(text.as_bytes().to_vec());
    }
    bail!("file_upload step has neither content_base64 nor content_utf8")
}

/// Compute lowercase hex SHA-256 of bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Load episodes from a `.jsonl` file, a `.json` file (single object or array),
/// or a directory containing `.jsonl`/`.json` files, and return the corpus plus
/// a deterministic SHA-256 digest over the exact input bytes.
pub fn load_episodes(path: &Path) -> Result<(Vec<Episode>, String)> {
    let mut files = Vec::new();
    if path.is_dir() {
        for entry in std::fs::read_dir(path)
            .with_context(|| format!("reading episode directory {}", path.display()))?
        {
            let entry = entry?;
            let p = entry.path();
            if p.is_file() {
                if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                    if ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("json") {
                        files.push(p);
                    }
                }
            }
        }
        files.sort();
    } else {
        files.push(path.to_path_buf());
    }
    if files.is_empty() {
        bail!(
            "no .jsonl or .json episode files found at {}",
            path.display()
        );
    }

    let mut hasher = Sha256::new();
    let mut episodes = Vec::new();
    for file_path in &files {
        let mut raw = Vec::new();
        File::open(file_path)
            .with_context(|| format!("opening {}", file_path.display()))?
            .read_to_end(&mut raw)?;
        hasher.update(&raw);
        let text = String::from_utf8(raw)
            .with_context(|| format!("episode file {} is not UTF-8", file_path.display()))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_json_ext = file_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if is_json_ext && trimmed.starts_with('[') {
            let batch: Vec<Episode> = serde_json::from_str(trimmed)
                .with_context(|| format!("parsing JSON array {}", file_path.display()))?;
            episodes.extend(batch);
        } else if is_json_ext && trimmed.starts_with('{') && !trimmed.contains("\n{") {
            let single: Episode = serde_json::from_str(trimmed)
                .with_context(|| format!("parsing JSON episode {}", file_path.display()))?;
            episodes.push(single);
        } else {
            let reader = BufReader::new(text.as_bytes());
            for (idx, line) in reader.lines().enumerate() {
                let line = line?;
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let ep: Episode = serde_json::from_str(line).with_context(|| {
                    format!("parsing JSONL {} line {}", file_path.display(), idx + 1)
                })?;
                episodes.push(ep);
            }
        }
    }

    if episodes.is_empty() {
        bail!(
            "episode corpus at {} contains zero episodes",
            path.display()
        );
    }
    for ep in &episodes {
        ep.validate()?;
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok((episodes, hex))
}

/// Write a slice of episodes as JSONL (one compact JSON object per line).
pub fn write_episodes_jsonl(path: &Path, episodes: &[Episode]) -> Result<String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::new(file);
    let mut hasher = Sha256::new();
    for ep in episodes {
        let mut line = serde_json::to_string(ep)?;
        line.push('\n');
        hasher.update(line.as_bytes());
        writer.write_all(line.as_bytes())?;
    }
    writer.flush()?;
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

/// Append a single episode line to a JSONL file.
pub fn append_episode_jsonl(path: &Path, ep: &Episode) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {} for append", path.display()))?;
    let line = serde_json::to_string(ep)?;
    writeln!(file, "{line}")?;
    file.flush()?;
    Ok(())
}

// ---------------------------------------------------------------- redaction

const MASK: &str = "[redacted]";

const SECRET_NAMES: [&str; 8] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "KEY",
    "CREDENTIAL",
    "AUTH",
    "COOKIE",
];

const SECRET_FLAGS: [&str; 10] = [
    "--password",
    "--passwd",
    "--pass",
    "--token",
    "--secret",
    "--api-key",
    "--apikey",
    "--access-key",
    "--auth",
    "--bearer",
];

/// Whether an environment or key name looks like it carries a secret.
pub fn is_secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_NAMES.iter().any(|word| upper.contains(word))
}

/// Redact secret values from an environment map before persisting an episode.
pub fn redact_env(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| {
            if is_secret_name(k) {
                (k.clone(), MASK.to_string())
            } else {
                (k.clone(), redact_text(v))
            }
        })
        .collect()
}

/// Mask common secret shapes in commands, URLs, headers, and error strings.
pub fn redact_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut mask_next = false;
    let mut rest = input;
    while !rest.is_empty() {
        let ws_len = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        if ws_len > 0 {
            out.push_str(&rest[..ws_len]);
            rest = &rest[ws_len..];
            continue;
        }
        let tok_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..tok_len];
        rest = &rest[tok_len..];

        if mask_next {
            out.push_str(MASK);
            mask_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" {
            out.push_str(token);
            mask_next = true;
            continue;
        }
        if SECRET_FLAGS.iter().any(|f| lower == *f) {
            out.push_str(token);
            mask_next = true;
            continue;
        }
        if let Some((flag, _val)) = token.split_once('=') {
            let flag_lower = flag.to_ascii_lowercase();
            if SECRET_FLAGS.iter().any(|f| flag_lower == *f) || is_secret_name(flag) {
                out.push_str(flag);
                out.push('=');
                out.push_str(MASK);
                continue;
            }
        }
        if let Some(masked) = mask_url_credentials(token) {
            out.push_str(&masked);
            continue;
        }
        if looks_like_token(token) {
            out.push_str(MASK);
            continue;
        }
        out.push_str(token);
    }
    out
}

fn mask_url_credentials(token: &str) -> Option<String> {
    let scheme_end = token.find("://")?;
    let after_scheme = &token[scheme_end + 3..];
    let slash = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..slash];
    let at = authority.rfind('@')?;
    Some(format!(
        "{}://{MASK}@{}",
        &token[..scheme_end],
        &after_scheme[at + 1..]
    ))
}

fn looks_like_token(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
    if trimmed.len() >= 16
        && (trimmed.starts_with("sk-")
            || trimmed.starts_with("sk_")
            || trimmed.starts_with("ghp_")
            || trimmed.starts_with("gho_")
            || trimmed.starts_with("glpat-")
            || trimmed.starts_with("xoxb-")
            || trimmed.starts_with("xoxp-")
            || trimmed.starts_with("AKIA")
            || trimmed.starts_with("AIza")
            || trimmed.starts_with("ih_")
            // Managed keys made before the IronHypervisor rename.
            || trimmed.starts_with("hm_"))
    {
        return true;
    }
    // JWT shape: eyJ<header>.<payload>.<sig>
    if trimmed.starts_with("eyJ") {
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|p| p.len() >= 6) {
            return true;
        }
    }
    false
}

/// Sanitize an endpoint URL for reports (strips embedded credentials if any).
pub fn sanitize_endpoint(url: &str) -> String {
    mask_url_credentials(url).unwrap_or_else(|| url.to_string())
}

// -------------------------------------------------- deterministic generator

/// Workload profile for [`generate_corpus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CorpusProfile {
    /// Multi-step POSIX terminal-agent RL workflow (inspect, write file, run, verify).
    TerminalRl,
    /// Lightweight command-only loop (compatible with minimal busybox/KVM guests).
    ExecOnly,
}

/// Deterministic xorshift64* PRNG so generated corpora are bit-for-bit identical
/// across platforms and Rust versions.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        if hi_inclusive <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi_inclusive - lo + 1))
    }
}

/// Generate a deterministic corpus of POSIX-compatible terminal-agent RL episodes.
#[allow(clippy::too_many_arguments)]
pub fn generate_corpus(
    count: usize,
    steps_per_episode: usize,
    seed: u64,
    profile: CorpusProfile,
    template: &str,
    cpus: u32,
    memory_mb: u32,
    api: ApiDialect,
) -> Vec<Episode> {
    let mut rng = SplitMix64(seed ^ 0x517c_c1b7_2722_0a95);
    let mut episodes = Vec::with_capacity(count);
    let steps_per_episode = steps_per_episode.max(1);

    for idx in 0..count {
        let ep_id = format!("ep-{:04}", idx + 1);
        let task_bucket = (idx % 64) + 1;
        let mut labels = BTreeMap::new();
        labels.insert("suite".to_string(), "terminal-rl".to_string());
        labels.insert("task".to_string(), format!("task-{task_bucket:02}"));

        let mut steps = Vec::with_capacity(steps_per_episode);
        let workdir = format!("/tmp/rl_{:04}", idx + 1);

        for s in 0..steps_per_episode {
            let seq = (s + 1) as u32;
            let delay_ms = if s == 0 { 0 } else { rng.range(10, 120) };
            let (kind, expected_exit) = match profile {
                CorpusProfile::ExecOnly => {
                    let cmd = match s % 4 {
                        0 => format!("mkdir -p {workdir} && echo step-{seq} > {workdir}/log.txt"),
                        1 => format!("wc -l {workdir}/log.txt"),
                        2 => format!("echo task-{task_bucket} >> {workdir}/log.txt && tail -n 1 {workdir}/log.txt"),
                        _ => format!("grep -q step-1 {workdir}/log.txt && echo ok-{seq}"),
                    };
                    (
                        StepKind::Exec {
                            command: cmd,
                            session_id: None,
                            cwd: None,
                            env: BTreeMap::new(),
                            timeout_secs: Some(30),
                        },
                        Some(0),
                    )
                }
                CorpusProfile::TerminalRl => {
                    if s == 0 {
                        (
                            StepKind::Exec {
                                command: format!("mkdir -p {workdir} && uname -s && pwd"),
                                session_id: None,
                                cwd: None,
                                env: BTreeMap::new(),
                                timeout_secs: Some(30),
                            },
                            Some(0),
                        )
                    } else if s == 1 && steps_per_episode >= 4 {
                        let script = format!(
                            "#!/bin/sh\nset -e\necho \"task={task_bucket} episode={ep_id}\"\n"
                        );
                        (
                            StepKind::FileUpload {
                                path: format!("{workdir}/run.sh"),
                                content_base64: None,
                                content_utf8: Some(script),
                            },
                            None,
                        )
                    } else if s == 2 && steps_per_episode >= 4 {
                        (
                            StepKind::Exec {
                                command: format!(
                                    "sh {workdir}/run.sh > {workdir}/out.txt && cat {workdir}/out.txt"
                                ),
                                session_id: None,
                                cwd: Some(workdir.clone()),
                                env: BTreeMap::new(),
                                timeout_secs: Some(30),
                            },
                            Some(0),
                        )
                    } else if s == 3 && steps_per_episode >= 5 {
                        (
                            StepKind::FileDownload {
                                path: format!("{workdir}/out.txt"),
                                expected_sha256: None,
                            },
                            None,
                        )
                    } else if s + 1 == steps_per_episode {
                        (
                            StepKind::Exec {
                                command: format!("test -d {workdir} && ls -1 {workdir} | wc -l"),
                                session_id: None,
                                cwd: None,
                                env: BTreeMap::new(),
                                timeout_secs: Some(30),
                            },
                            Some(0),
                        )
                    } else {
                        let n = rng.range(10, 50);
                        let cmd = match s.saturating_sub(4) % 3 {
                            0 => format!("echo item-{seq}-{n} >> {workdir}/trace.log && wc -l {workdir}/trace.log"),
                            1 => format!("awk 'END{{print NR}}' {workdir}/trace.log 2>/dev/null || wc -l {workdir}/trace.log"),
                            _ => format!("ls -la {workdir} >/dev/null && printf 'ok-%d\\n' {seq}"),
                        };
                        (
                            StepKind::Exec {
                                command: cmd,
                                session_id: None,
                                cwd: None,
                                env: BTreeMap::new(),
                                timeout_secs: Some(30),
                            },
                            Some(0),
                        )
                    }
                }
            };

            steps.push(Step {
                seq,
                delay_ms,
                kind,
                recorded_exit_code: expected_exit,
                recorded_duration_ms: None,
            });
        }

        episodes.push(Episode {
            schema_version: EPISODE_SCHEMA_VERSION,
            episode_id: ep_id,
            recorded_at: None,
            source_api: api,
            sandbox: SandboxSpec {
                template: template.to_string(),
                cpus,
                memory_mb,
                timeout_secs: 300,
                labels,
                env: BTreeMap::new(),
            },
            steps,
        });
    }

    episodes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_secret_shapes() {
        let auth_header = format!("{} {}", "Authorization:", "Bearer tok123456");
        let cmd = format!(
            "API_KEY=supersecret http-client -H '{auth_header}' https://user:pw@example.com/a --token xyz"
        );
        assert_eq!(
            redact_text(&cmd),
            "API_KEY=[redacted] http-client -H 'Authorization: Bearer [redacted] https://[redacted]@example.com/a --token [redacted]"
        );
        let synthetic_key = format!("{}-{}", "sk-ant-api03", "abcdefghijklmnopqrstuvwxyz0123456");
        assert_eq!(
            redact_text(&format!("echo {synthetic_key}")),
            "echo [redacted]"
        );
        assert_eq!(redact_text("ls -la /tmp"), "ls -la /tmp");
    }

    #[test]
    fn generator_is_deterministic_and_valid() {
        let a = generate_corpus(
            8,
            6,
            42,
            CorpusProfile::TerminalRl,
            "base",
            1,
            512,
            ApiDialect::DaytonaV0,
        );
        let b = generate_corpus(
            8,
            6,
            42,
            CorpusProfile::TerminalRl,
            "base",
            1,
            512,
            ApiDialect::DaytonaV0,
        );
        assert_eq!(a, b);
        for ep in &a {
            ep.validate().unwrap();
            assert_eq!(ep.steps.len(), 6);
        }
    }
}
