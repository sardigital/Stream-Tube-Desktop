//! Voice-over translation backends over vot-cli: the HTTP bridge (a thin
//! service over vot-cli, docker-compose in vot-bridge/) and the local vot-cli
//! spawn. Calls are blocking on purpose - the player runs them via
//! `blocking` on the background pool, like every other service in `api/`.

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// The bridge kills a stuck vot-cli itself; this covers a hung or restarted
/// bridge.
const JOB_TIMEOUT: Duration = Duration::from_secs(300);

fn agent() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            .http_status_as_error(false) // surface the server's error body ourselves
            .build()
            .new_agent()
    })
}

/// Для openai-бэкенда: транскрипция длинных видео идёт минутами (whisper на
/// CPU ~3× realtime), 30-секундный глобальный таймаут рвал её посреди работы.
fn agent_long() -> &'static ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(1800)))
            .http_status_as_error(false)
            .build()
            .new_agent()
    })
}

/// Turns a non-2xx response into an error carrying the server's message.
fn http_error(r: &mut ureq::http::Response<ureq::Body>, stage: &str) -> anyhow::Error {
    let status = r.status();
    let body = r.body_mut().read_to_string().unwrap_or_default();
    let body: String = body.chars().take(300).collect();
    anyhow!("{stage} HTTP {}: {}", status.as_u16(), body.trim())
}

#[derive(Deserialize)]
struct Job {
    #[serde(default)]
    id: String,
    status: String,
    #[serde(default)]
    audio_url: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn bridge_base() -> Result<(String, Option<String>)> {
    let s = crate::store::settings_snapshot();
    let base = s.vot_bridge_url.trim().trim_end_matches('/').to_owned();
    if base.is_empty() {
        return Err(anyhow!("voice-over translation server is not configured"));
    }
    let token = s.vot_token.trim().to_owned();
    Ok((base, (!token.is_empty()).then_some(token)))
}

/// Asks for a translation of `video_id` into `reslang` and waits for it to
/// finish. Backend per settings: HTTP bridge (poll) or local vot-cli
/// (spawn + wait). The OpenAI-compatible pipeline lives in
/// `feature/vot-translation`. Returns the URL/path of the audio file - the
/// player substitutes it into the mpv EDL source.
pub fn translate(video_id: &str, reslang: &str) -> Result<String> {
    let s = crate::store::settings_snapshot();
    match s.vot_backend.as_str() {
        "local" => translate_local(video_id, reslang),
        _ => translate_bridge(video_id, reslang),
    }
}

// ------------------------------------------------------------- bridge

/// Asks the bridge to translate `video_id` into `reslang` and polls until the
/// track is ready. Returns an absolute URL of the audio file - the player
/// feeds it to mpv's EDL source instead of the original track.
fn translate_bridge(video_id: &str, reslang: &str) -> Result<String> {
    let (base, token) = bridge_base()?;
    let payload = serde_json::json!({
        "url": format!("https://www.youtube.com/watch?v={video_id}"),
        "reslang": reslang,
    });
    let mut rb = agent().post(&format!("{base}/v1/translate"));
    if let Some(t) = &token {
        rb = rb.header("Authorization", &format!("Bearer {t}"));
    }
    let job: Job = rb
        .send_json(&payload)
        .with_context(|| "translation request to vot-bridge failed")?
        .body_mut()
        .read_json()
        .context("vot-bridge returned invalid JSON")?;

    let deadline = Instant::now() + JOB_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            return Err(anyhow!("translation timed out after {}s", JOB_TIMEOUT.as_secs()));
        }
        std::thread::sleep(POLL_INTERVAL);
        let mut rb = agent().get(&format!("{base}/v1/translate/{}", job.id));
        if let Some(t) = &token {
            rb = rb.header("Authorization", &format!("Bearer {t}"));
        }
        let st: Job = rb
            .call()
            .context("lost connection to vot-bridge")?
            .body_mut()
            .read_json()
            .context("vot-bridge returned invalid JSON")?;
        match st.status.as_str() {
            "done" => {
                let url = st.audio_url.ok_or_else(|| anyhow!("bridge returned no audio url"))?;
                return Ok(format!("{base}{url}"));
            }
            "failed" => {
                return Err(anyhow!(
                    "{}",
                    st.error.unwrap_or_else(|| "translation failed".into())
                ))
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fails_without_configured_bridge() {
        crate::store::update_settings(|s| s.vot_bridge_url = String::new());
        assert!(translate("dQw4w9WgXcQ", "ru").is_err());
    }
}

// ------------------------------------------------------------- local

/// Local backend: spawns vot-cli on this machine (vot_cli_path in the
/// settings, like ytdlp_path). Cache: <data_dir>/vot/<videoId>.<reslang>.mp3.
/// Blocking call with a hard timeout; the vot-cli JSON is small and is read
/// from the pipe in full after the process exits (no pipe overflow).
fn translate_local(video_id: &str, reslang: &str) -> Result<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let s = crate::store::settings_snapshot();
    let cli = s.vot_cli_path.trim();
    if cli.is_empty() {
        return Err(anyhow!("vot-cli path is not configured (vot_cli_path)"));
    }
    let dir = crate::store::data_dir().join("vot");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("cannot create cache dir {}", dir.display()))?;
    let target = dir.join(format!("{video_id}.{reslang}.mp3"));
    if target.is_file() {
        return Ok(target.to_string_lossy().replace('\\', "/"));
    }

    let url = format!("https://www.youtube.com/watch?v={video_id}");
    let outdir = format!("--outdir={}", dir.to_string_lossy());
    let reslang_flag = format!("--reslang={reslang}");
    let mut cmd = Command::new(cli);
    cmd.args(["--json", "--no-title", "--no-visual", &reslang_flag, &outdir, &url])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // a console exe would otherwise pop an empty window (all output goes to pipes)
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn vot-cli: {cli}"))?;

    let deadline = Instant::now() + JOB_TIMEOUT;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                return Err(anyhow!("vot-cli timed out after {}s", JOB_TIMEOUT.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(200)),
        }
    };

    let mut stdout = String::new();
    if let Some(mut p) = child.stdout.take() {
        let _ = p.read_to_string(&mut stdout);
    }
    let mut stderr = String::new();
    if let Some(mut p) = child.stderr.take() {
        let _ = p.read_to_string(&mut stderr);
    }
    if !status.success() {
        let tail: String = stderr.trim().chars().rev().take(300).collect();
        let tail: String = tail.chars().rev().collect();
        return Err(anyhow!(
            "vot-cli exited with {}: {}",
            status.code().unwrap_or(-1),
            tail
        ));
    }

    const BRACE_A: char = '{';
    const BRACE_B: char = '}';
    let (a, b) = (stdout.find(BRACE_A), stdout.rfind(BRACE_B));
    let json_txt = a
        .zip(b)
        .filter(|(a, b)| b > a)
        .map(|(a, b)| &stdout[a..=b])
        .context("vot-cli produced no JSON output")?;
    let parsed: serde_json::Value =
        serde_json::from_str(json_txt).context("vot-cli returned invalid JSON")?;
    let r = parsed
        .get("results")
        .and_then(|v| v.get(0))
        .context("vot-cli returned no results")?;
    // anyhow::context requires a 'static message - take an owned one
    let err_msg = r
        .get("error")
        .and_then(|e| e.as_str())
        .unwrap_or("no output file")
        .to_owned();
    let produced = r
        .get("outputPath")
        .or_else(|| r.get("output_path"))
        .and_then(|v| v.as_str())
        .context(err_msg)?
        .to_owned();

    // stable cache name <videoId>.<reslang>.<ext> - instant cache hits
    let ext = std::path::Path::new(&produced)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_else(|| ".mp3".into());
    let final_path = dir.join(format!("{video_id}.{reslang}{ext}"));
    if final_path != std::path::Path::new(&produced) {
        std::fs::rename(&produced, &final_path)
            .or_else(|_| std::fs::copy(&produced, &final_path).map(|_| ()))
            .with_context(|| format!("cannot move {} into cache", produced))?;
    }
    Ok(final_path.to_string_lossy().replace('\\', "/"))
}
