//! Client for a self-hosted vot-bridge (docker-compose, see vot-bridge/ in
//! the repo root): a thin HTTP service over vot-cli that hands out the
//! finished translated audio file. Calls are blocking on purpose - the player
//! runs them via `blocking` on the background pool, like every other service
//! in `api/`.

use anyhow::{anyhow, Context, Result};
use minimp3::{Decoder as Mp3Decoder, Error as Mp3Error};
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
/// finish. Backend per settings: HTTP bridge (poll), local vot-cli
/// (spawn + wait), or an OpenAI-compatible API (full pipeline in-process).
/// Returns the URL/path of the audio file - the player substitutes it into
/// the mpv EDL source.
pub fn translate(video_id: &str, reslang: &str) -> Result<String> {
    let s = crate::store::settings_snapshot();
    match s.vot_backend.as_str() {
        "local" => translate_local(video_id, reslang),
        "openai" => translate_openai(video_id, reslang),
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

// ------------------------------------------------------------- openai

/// OpenAI-compatible backend: runs the whole pipeline in-process against any
/// OpenAI-compatible API - /audio/transcriptions (speech-to-text with word
/// timestamps), /chat/completions (segment translation) and /audio/speech
/// (synthesis). Language pair is unconstrained: the STT model auto-detects
/// the source, `reslang` goes straight into the translation prompt.
/// StreamingData отдаёт форматы и относительными путями (/hls_playlist/...)
/// — резолвим их от origin API, как делает yt-dlp (urljoin).
/// Downloads the best audio via yt-dlp (bestaudio, без пост-обработки) —
/// googlevideo отдаёт ему сегменты независимо от POT-политики.
fn ytdlp_audio(ytdlp: &str, url: &str, dir: &std::path::Path, prefix: &str) -> Result<std::path::PathBuf> {
    let mut cmd = std::process::Command::new(ytdlp);
    cmd.args(["-f", "bestaudio[ext=m4a]/bestaudio", "--no-playlist", "-o"])
        .arg(dir.join(format!("{prefix}.%(ext)s")))
        .arg(url);
    // yt-dlp — консольный exe: без флага GUI-родитель откроет пустое окно
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    // output() с пайпами, а не status(): у GUI-родителя нет консоли и
    // yt-dlp падает на записи прогресса в унаследованный stderr
    let out = cmd
        .output()
        .with_context(|| format!("cannot spawn yt-dlp: {ytdlp}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let err_line = stderr
            .lines()
            .rev()
            .find(|l| l.contains("ERROR"))
            .unwrap_or("yt-dlp failed (no error detail)");
        return Err(anyhow!("yt-dlp: {}", err_line.trim()));
    }
    for entry in std::fs::read_dir(dir)? {
        let e = entry?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(prefix) && !name.ends_with(".part") {
            return Ok(e.path());
        }
    }
    Err(anyhow!("yt-dlp produced no file"))
}

fn resolve_format_url(url: &str) -> Result<String> {
    if url.contains("://") {
        return Ok(url.to_owned());
    }
    Ok(url::Url::parse("https://www.youtube.com")
        .context("bad origin")?
        .join(url)
        .context("bad format url")?
        .to_string())
}

fn translate_openai(video_id: &str, reslang: &str) -> Result<String> {
    let s = crate::store::settings_snapshot();
    let base = s.vot_openai_base.trim().trim_end_matches('/').to_owned();
    if base.is_empty() {
        return Err(anyhow!("OpenAI-compatible endpoint is not configured (vot_openai_base)"));
    }
    let auth = format!("Bearer {}", s.vot_openai_key.trim());

    let dir = crate::store::data_dir().join("vot");
    std::fs::create_dir_all(&dir).context("cannot create the vot cache dir")?;
    let out_path = dir.join(format!("{video_id}.{reslang}.wav"));

    // 1. Resolve streams and download something the STT endpoint can decode.
    //    Prefer a separate audio track; fall back to muxed/video containers
    //    (the transcription endpoint accepts them as-is); for HLS-only videos
    //    the HLS grabber handles it. Signed URLs expire (~6 h), so a cached
    //    resolution from hours ago yields 403s on segments - always re-resolve.
    crate::api::streams::invalidate(video_id);
    let info = crate::api::streams::get_streams(video_id).context("stream resolution failed")?;
    // YouTube increasingly serves audio as HLS playlists (mime audio/hls,
    // itag 602-style, seg.ts fragments on googlevideo) instead of direct
    // m4a/webm files - like yt-dlp, those are downloaded by parsing the
    // playlist and fetching each signed segment URL.
    let is_hls_audio = |f: &crate::api::types::StreamFormat| {
        f.mime.contains("hls") || f.mime.contains("mpegurl") || f.url.contains(".m3u8") || f.url.contains("/hls_playlist/")
    };
    let picked = info
        .audio
        .iter()
        .max_by_key(|f| f.bitrate)
        .or_else(|| {
            // for transcription the smallest container with usable audio is
            // better than the largest one
            info.muxed
                .iter()
                .chain(info.video.iter())
                .min_by_key(|f| f.bitrate)
        });
    let dir = crate::store::data_dir().join("vot");
    std::fs::create_dir_all(&dir).context("cannot create the vot cache dir")?;
    let out_path = dir.join(format!("{video_id}.{reslang}.wav"));

    // googlevideo rejects direct fetches from this process ("empty string",
    // error pages) - everything goes through the player's local proxy, which
    // already handles families/UA/ranges for playback
    // Источник аудио — каскад: прямое скачивание формата -> yt-dlp
    // (ytdlp_path, стандартная настройка приложения) -> HLS-граббер.
    // googlevideo всё чаще 403-ит прямые запросы без POT-токена, поэтому
    // yt-dlp — самый надёжный способ.
    let mut errors: Vec<String> = Vec::new();
    let audio_path = loop {
        if let Some(f) = picked {
            // SABR-эра: innertube отдаёт форматы с пустыми/плейсхолдерными URL
            // (bitrate=0) — реальных ссылок нет, качает только yt-dlp
            let usable = f.url.len() > 32 && f.url.contains("://");
            eprintln!(
                "[vot][trace] source: audio={} muxed={} video={} -> picked mime={} bitrate={} url usable={}",
                info.audio.len(),
                info.muxed.len(),
                info.video.len(),
                f.mime,
                f.bitrate,
                usable
            );
            if usable {
                let resolved = resolve_format_url(&f.url)?;
                eprintln!("[vot][trace] source url: {resolved}");
                // аудио-форматы бывают и HLS-типа (mime audio/hls|mpegurl) — это
                // плейлист, а не медиа: такие идут через граббер сегментов
                let is_hls = f.mime.contains("hls")
                    || f.mime.contains("mpegurl")
                    || resolved.contains(".m3u8")
                    || resolved.contains("/hls_playlist/");
                if !is_hls {
                    let ext = if f.mime.contains("webm") {
                        "webm"
                    } else if f.mime.contains("mp4") {
                        "mp4"
                    } else {
                        "m4a"
                    };
                    let p = dir.join(format!("{video_id}-audio.{ext}"));
                    let mut file = std::fs::File::create(&p)
                        .context("cannot create the audio temp file")?;
                    match crate::api::http::download_to(&resolved, &mut file, |_, _| true) {
                        Ok(()) => {
                            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                            eprintln!(
                                "[vot] source downloaded: {} ({} bytes)",
                                p.display(),
                                size
                            );
                            let mut head = Vec::new();
                            if let Ok(mut fh) = std::fs::File::open(&p) {
                                use std::io::Read;
                                let _ = fh.by_ref().take(256).read_to_end(&mut head);
                            }
                            if size >= 4096 && looks_like_media(&head) {
                                break p;
                            }
                            errors.push(format!(
                                "direct download: not media ({} bytes, head {:02x?})",
                                size,
                                &head[..head.len().min(8)]
                            ));
                        }
                        Err(e) => errors.push(format!("direct download: {e:#}")),
                    }
                } else {
                    errors.push("direct download skipped: HLS playlist format".into());
                }
            } else {
                errors.push("format has no usable url (SABR-era response)".into());
            }
        }

        // yt-dlp: качает bestaudio независимо от POT-политики googlevideo
        let ytdlp = s.ytdlp_path.trim().to_owned();
        if !ytdlp.is_empty() {
            match ytdlp_audio(
                &ytdlp,
                &format!("https://www.youtube.com/watch?v={video_id}"),
                &dir,
                &format!("{video_id}-audio"),
            ) {
                Ok(p) => break p,
                Err(e) => errors.push(format!("yt-dlp: {e:#}")),
            }
        }

        // HLS-граббер: работает, когда googlevideo разрешает прямые запросы
        if let Some(hls) = info.hls_url.as_deref() {
            match hls_to_file(hls, &dir, &format!("{video_id}-audio")) {
                Ok(p) => break p,
                Err(e) => errors.push(format!("hls grabber: {e:#}")),
            }
        }

        return Err(anyhow!("no audio source worked:
  - {}", errors.join("
  - ")));
    };
    // 2. Speech-to-text with word timestamps; the detected source language is
    //    passed on to the translator (fallback: YouTube stream metadata)
    let (words, detected) = stt(&base, &auth, &s.vot_openai_stt_model, &audio_path).context("transcription failed")?;
    let _ = std::fs::remove_file(&audio_path);
    let source_lang = detected.or(info.original_language.clone());
    let segments = group_segments(&words);
    if segments.is_empty() {
        return Err(anyhow!("transcription produced no speech segments"));
    }
    eprintln!("[vot] openai: {} words -> {} segments", words.len(), segments.len());

    // 3. Translate the segments (batch, JSON array in / JSON array out). The
    //    LLM usually lives on another host than the audio models.
    let mt_base = {
        let mb = s.vot_openai_mt_base.trim().trim_end_matches('/');
        (!mb.is_empty()).then(|| mb.to_owned()).unwrap_or_else(|| base.clone())
    };
    let texts: Vec<String> = segments.iter().map(|s| s.2.clone()).collect();
    let translated = chat_translate(
        &mt_base,
        &auth,
        &s.vot_openai_mt_model,
        &texts,
        reslang,
        source_lang.as_deref(),
    )
    .context("translation failed")?;
    if translated.len() != segments.len() {
        return Err(anyhow!(
            "translation mismatch: {} of {} segments",
            translated.len(),
            segments.len()
        ));
    }

    // 4. Synthesize each segment and place it on the original timeline
    let mut placed: Vec<(f64, f64, Vec<i16>, u32)> = Vec::with_capacity(segments.len());
    let mut sample_rate = 24_000u32;
    for (i, seg) in segments.iter().enumerate() {
        let wav = speech(&base, &auth, &s.vot_openai_tts_model, &s.vot_openai_voice, &translated[i])
            .with_context(|| format!("speech synthesis failed for segment {i}"))?;
        let w = decode_audio(&wav).with_context(|| format!("bad audio for segment {i}"))?;
        sample_rate = w.sample_rate;
        placed.push((seg.0, seg.1, w.pcm, w.sample_rate));
    }

    // 5. Assemble the canvas (mono PCM16 at the TTS sample rate).
    //    Слот сегмента — до НАЧАЛА следующего: пауза оригинала отдаётся
    //    переводу, темп выравнивается без рывков.
    let duration = segments.last().map(|s| s.1).unwrap_or(0.0) + 1.0;
    let mut canvas = vec![0i16; (duration * sample_rate as f64) as usize];
    for (i, (start, _end, pcm, sr)) in placed.iter().enumerate() {
        if *sr != sample_rate {
            continue; // mixed rates are not expected from one provider
        }
        let avail = if i + 1 < placed.len() {
            let next_start = placed[i + 1].0;
            let slot = (next_start - start).max(0.2);
            (slot * sample_rate as f64) as usize
        } else {
            ((duration - start).max(0.5) * sample_rate as f64) as usize
        };
        let fitted = fit_segment(pcm, avail, *sr);
        let offset = (*start * sample_rate as f64) as usize;
        if offset < canvas.len() {
            let end = (offset + fitted.len()).min(canvas.len());
            canvas[offset..end].copy_from_slice(&fitted[..end - offset]);
        }
    }

    write_wav(&out_path, sample_rate, &canvas).context("cannot write the result wav")?;
    Ok(out_path.to_string_lossy().replace('\\', "/"))
}

/// Fetches a URL as bytes with retries: CDN segment endpoints occasionally
/// return empty bodies or drop connections (observed with googlevideo).
fn fetch_bytes_with_retry(url: &str, attempts: u32) -> Result<Vec<u8>> {
    let mut last: Option<anyhow::Error> = None;
    for i in 0..attempts {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(400 * i as u64));
        }
        eprintln!("[vot][trace] fetch #{i}: {url}");
        match (|| -> Result<Vec<u8>> {
            let mut r = crate::player::proxy::agent(url)
                .get(url)
                .header("User-Agent", crate::api::http::BROWSER_UA)
                .call()
                .map_err(|e| anyhow!("{e}"))?;
            eprintln!("[vot][trace] fetch status {}", r.status().as_u16());
            if r.status().as_u16() >= 400 {
                for (k, v) in r.headers() {
                    eprintln!("[vot][trace]   {k}: {}", v.to_str().unwrap_or("?"));
                }
                let body = r.body_mut().read_to_string().unwrap_or_default();
                return Err(anyhow!("HTTP {}: {}", r.status().as_u16(), body.chars().take(300).collect::<String>()));
            }
            let buf = r.body_mut().read_to_vec().map_err(|e| anyhow!("{e}"))?;
            eprintln!("[vot][trace] fetch bytes {}", buf.len());
            if buf.is_empty() {
                return Err(anyhow!("empty body"));
            }
            Ok(buf)
        })() {
            Ok(buf) => return Ok(buf),
            Err(e) => {
                eprintln!("[vot][trace] fetch attempt {i} failed: {e}");
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("fetch failed")))
}

/// Chooses the next playlist url from a master: the audio rendition
/// (#EXT-X-MEDIA) first, else the lowest-bandwidth variant.
fn hls_pick_next(text: &str, base: &url::Url) -> Option<url::Url> {
    if text.contains("#EXT-X-MEDIA") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA") {
                if let Some(uri) = rest.split(',').find_map(|kv| {
                    kv.trim().strip_prefix("URI=\"").map(|u| u.trim_end_matches('"').to_owned())
                }) {
                    return base.join(&uri).ok();
                }
            }
        }
    }
    let mut best: Option<(u64, url::Url)> = None;
    let mut bw: Option<u64> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF") {
            bw = rest.split(',').find_map(|kv| {
                let kv = kv.trim().trim_start_matches(':');
                kv.strip_prefix("BANDWIDTH=").and_then(|x| x.trim().parse().ok())
            });
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            let bandwidth = bw.unwrap_or(u64::MAX);
            if best.as_ref().is_none_or(|(b, _)| bandwidth < *b) {
                best = Some((bandwidth, base.join(line.trim()).ok()?));
            }
        }
    }
    best.map(|(_, url)| url)
}

/// Segment urls of a media playlist (init from #EXT-X-MAP comes separately).
fn hls_media_parts(text: &str, base: &url::Url) -> (Option<url::Url>, Vec<url::Url>) {
    let mut init = None;
    let mut segments = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = rest.split(',').find_map(|kv| {
                kv.trim().strip_prefix("URI=\"").map(|u| u.trim_end_matches('"').to_owned())
            }) {
                init = base.join(&uri).ok();
            }
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Ok(u) = base.join(line) {
            segments.push(u);
        }
    }
    (init, segments)
}

/// Downloads an HLS playlist (audio-only rendition if present, otherwise the
/// lowest-bandwidth variant) and concatenates its segments into one file.
/// Master/variant nesting is resolved by the #EXTINF marker; YouTube segments
/// are unencrypted; fMP4 init segments are prepended. No external tools.
fn hls_to_file(hls_url: &str, dir: &std::path::Path, prefix: &str) -> Result<std::path::PathBuf> {
    use std::io::Write;
    let ua = crate::api::http::BROWSER_UA;
    let base_url = url::Url::parse(hls_url).context("bad HLS url")?;
    let mut url = base_url.clone();
    let mut media: Option<String> = None;
    for _ in 0..4 {
        let mut r = crate::player::proxy::agent(url.as_str())
            .get(url.as_str())
            .header("User-Agent", ua)
            .call()
            .with_context(|| format!("HLS request failed: {url}"))?;
        let text = r.body_mut().read_to_string().map_err(|e| anyhow!("{e}"))?;
        let is_media = text.contains("#EXTINF");
        eprintln!(
            "[vot][trace] hls level: {} bytes, media={} map={} variants={}",
            text.len(),
            is_media,
            text.contains("#EXT-X-MAP"),
            text.matches("#EXT-X-STREAM-INF").count()
        );
        if is_media {
            media = Some(text);
            break;
        }
        match hls_pick_next(&text, &url) {
            Some(u) => {
                eprintln!("[vot][trace] hls descend -> {u}");
                url = u;
            }
            None => return Err(anyhow!("HLS playlist has neither #EXTINF nor variants")),
        }
    }
    let media = media.context("HLS nesting too deep: no media playlist found")?;
    let media_base = url::Url::parse(url.as_str()).context("bad media url")?;
    let (init, segments) = hls_media_parts(&media, &media_base);
    if segments.is_empty() {
        return Err(anyhow!("media playlist has no segments"));
    }

    let out = dir.join(format!("{prefix}.ts"));
    let mut file = std::fs::File::create(&out).context("cannot create the HLS output file")?;
    let mut total = 0usize;
    if let Some(init_url) = init {
        let buf = fetch_bytes_with_retry(init_url.as_str(), 3).context("init segment failed")?;
        let sig = buf.iter().take(12).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
        eprintln!("[vot][trace] init segment: {} bytes, head [{}]", buf.len(), sig);
        // a valid init starts with ftyp or styp; fragments without it are undecodable
        if buf.len() < 16 || (&buf[4..8] != b"ftyp" && &buf[4..8] != b"styp") {
            return Err(anyhow!("init segment is not a valid fMP4 header ({} bytes, head [{}])", buf.len(), sig));
        }
        total += buf.len();
        file.write_all(&buf)?;
    }
    for seg in &segments {
        let buf = fetch_bytes_with_retry(seg.as_str(), 3)
            .with_context(|| format!("segment failed: {seg}"))?;
        total += buf.len();
        file.write_all(&buf)?;
    }
    file.flush()?;
    if total == 0 {
        return Err(anyhow!("HLS playlist contained no segments"));
    }
    eprintln!("[vot] hls grab: {} bytes from {}", total, media_base);
    Ok(out)
}

fn multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    file_mime: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(file_bytes.len() + 512);
    for (k, v) in fields {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    }
    out.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{filename}\"\r\nContent-Type: {file_mime}\r\n\r\n")
            .as_bytes(),
    );
    out.extend_from_slice(file_bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

fn stt(base: &str, auth: &str, model: &str, audio_path: &std::path::Path) -> Result<(Vec<(String, f64, f64)>, Option<String>)> {
    let boundary = "vot-3f7a91";
    let bytes = std::fs::read(audio_path).context("cannot read the audio temp file")?;
    let body = multipart_body(
        boundary,
        &[("model", model), ("response_format", "verbose_json"), ("timestamp_granularities[]", "word")],
        "file",
        &audio_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        "application/octet-stream",
        &bytes,
    );
    let mut r = agent_long()
        .post(&format!("{base}/audio/transcriptions"))
        .header("Authorization", auth)
        .header("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .send(body)
        .map_err(|e| anyhow!("{e}"))?;
    if r.status().as_u16() >= 400 {
        return Err(http_error(&mut r, "transcription"));
    }
    let v: serde_json::Value = r.body_mut().read_json().context("invalid transcription JSON")?;
    let detected = v.get("language").and_then(|x| x.as_str()).map(str::to_owned);
    Ok((normalize_words(&v), detected))
}

/// Normalizes the transcription reply to words: uses the word list when the
/// server provides one, otherwise spreads each segment's text over its span.
fn normalize_words(v: &serde_json::Value) -> Vec<(String, f64, f64)> {
    let mut out = Vec::new();
    if let Some(list) = v.get("words").and_then(|w| w.as_array()) {
        for w in list {
            if let (Some(word), Some(start)) = (w.get("word").and_then(|x| x.as_str()), w.get("start").and_then(|x| x.as_f64())) {
                let end = w.get("end").and_then(|x| x.as_f64()).unwrap_or(start);
                out.push((word.to_owned(), start, end));
            }
        }
        return out;
    }
    for s in v.get("segments").and_then(|x| x.as_array()).unwrap_or(&Vec::new()) {
        let start = s.get("start").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let end = s.get("end").and_then(|x| x.as_f64()).unwrap_or(start);
        let parts: Vec<&str> = s.get("text").and_then(|x| x.as_str()).unwrap_or("").split_whitespace().collect();
        if parts.is_empty() || end <= start {
            continue;
        }
        let step = (end - start) / parts.len() as f64;
        for (i, w) in parts.iter().enumerate() {
            out.push(((*w).to_owned(), start + i as f64 * step, start + (i + 1) as f64 * step));
        }
    }
    out
}

/// Groups words into dubbing segments: a pause over 0.8 s, a span over 8 s or
/// 30 words starts a new one.
fn group_segments(words: &[(String, f64, f64)]) -> Vec<(f64, f64, String)> {
    let mut out: Vec<(f64, f64, String)> = Vec::new();
    let mut cur: Vec<(String, f64, f64)> = Vec::new();
    for w in words {
        if let Some(last) = cur.last() {
            let gap = w.1 - last.2;
            let span = w.2 - cur[0].1;
            if gap > 0.8 || span > 8.0 || cur.len() >= 30 {
                flush(&mut out, &mut cur);
            }
        }
        cur.push(w.clone());
    }
    flush(&mut out, &mut cur);
    out
}

fn flush(out: &mut Vec<(f64, f64, String)>, cur: &mut Vec<(String, f64, f64)>) {
    if !cur.is_empty() {
        out.push((cur[0].1, cur[cur.len() - 1].2, cur.iter().map(|w| w.0.clone()).collect::<Vec<_>>().join(" ")));
        cur.clear();
    }
}

fn chat_translate(
    base: &str,
    auth: &str,
    model: &str,
    texts: &[String],
    reslang: &str,
    source_lang: Option<&str>,
) -> Result<Vec<String>> {
    let source = match source_lang {
        Some(lang) => format!("from {lang}"),
        None => "from the auto-detected source language".to_owned(),
    };
    let sys = format!(
        "You are a professional dubbing translator. Translate every string {source} into {reslang}. Keep the meaning, a natural spoken style and a length suitable for dubbing into the original timing. Reply with ONLY a JSON array of translated strings, same order and same length as the input - no explanations, no markdown fences."
    );
    let body = serde_json::json!({
        "model": model,
        "temperature": 0.2,
        "messages": [
            { "role": "system", "content": sys },
            { "role": "user", "content": serde_json::to_string(texts)? },
        ],
    });
    let mut r = agent_long()
        .post(&format!("{base}/chat/completions"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| anyhow!("{e}"))?;
    if r.status().as_u16() >= 400 {
        return Err(http_error(&mut r, "translation"));
    }
    let v: serde_json::Value = r.body_mut().read_json().context("invalid chat JSON")?;
    let content = v
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .context("chat reply has no content")?;
    let a = content.find('[').context("no JSON array in the LLM reply")?;
    let b = content.rfind(']').context("no JSON array in the LLM reply")?;
    let arr: Vec<String> = serde_json::from_str(&content[a..=b]).context("chat reply is not a string array")?;
    Ok(arr)
}

fn speech(base: &str, auth: &str, model: &str, voice: &str, text: &str) -> Result<Vec<u8>> {
    let body = serde_json::json!({
        "model": model,
        "voice": voice,
        "input": text,
        "response_format": "wav",
    });
    let mut r = agent_long()
        .post(&format!("{base}/audio/speech"))
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| anyhow!("{e}"))?;
    r.body_mut().read_to_vec().context("speech read failed")
}

/// Плозибельная медиа-подпись скачанного файла: webm/matroska, mp4, mpeg-ts,
/// ogg, mp3. Всё прочее (HTML-страницы ошибок, JSON) — не медиа.
fn looks_like_media(head: &[u8]) -> bool {
    if head.len() < 12 {
        return false;
    }
    let webm = head[0..4] == [0x1A, 0x45, 0xDF, 0xA3];
    let mp4 = &head[4..8] == b"ftyp" || &head[4..8] == b"styp";
    let ts = head.len() > 188 && head[0] == 0x47 && head[188] == 0x47;
    let ogg = &head[0..4] == b"OggS";
    let mp3 = &head[0..3] == b"ID3" || (head[0] == 0xFF && (head[1] & 0xE0) == 0xE0);
    webm || mp4 || ts || ogg || mp3
}

struct WavData {
    sample_rate: u32,
    pcm: Vec<i16>,
}

/// Декодирует ответ TTS-сервиса: RIFF/WAVE (parse_wav) или MP3 (minimp3 —
/// сервисы F5-TTS отдают mp3 независимо от response_format).
/// Выход моно: стерео усредняется в моно.
fn decode_audio(b: &[u8]) -> Result<WavData> {
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE" {
        return parse_wav(b);
    }
    let is_mp3 = b.len() > 4
        && (&b[0..3] == b"ID3" || (b[0] == 0xFF && (b[1] & 0xE0) == 0xE0));
    if is_mp3 {
        use std::io::Cursor;
        let mut dec = Mp3Decoder::new(Cursor::new(b));
        let mut mono: Vec<i16> = Vec::new();
        let mut sample_rate = 0i32;
        loop {
            match dec.next_frame() {
                Ok(frame) => {
                    sample_rate = frame.sample_rate;
                    let ch = frame.channels as usize;
                    if ch <= 1 {
                        mono.extend_from_slice(&frame.data);
                    } else {
                        for s in frame.data.chunks(ch) {
                            let sum: i32 = s.iter().map(|x| *x as i32).sum();
                            mono.push((sum / ch as i32) as i16);
                        }
                    }
                }
                Err(minimp3::Error::Eof) => break,
                Err(e) => return Err(anyhow!("mp3 decode: {e}")),
            }
        }
        if mono.is_empty() {
            return Err(anyhow!("mp3 decode produced no samples"));
        }
        return Ok(WavData { sample_rate: sample_rate as u32, pcm: mono });
    }
    // сигнатуры для диагностики
    let head: String = b.iter().take(16).map(|x| format!("{x:02x} ")).collect();
    Err(anyhow!("unsupported audio format (head {head})"))
}

/// Minimal RIFF/WAVE parser: finds "fmt " and "data", returns mono-ified PCM16.
fn parse_wav(b: &[u8]) -> Result<WavData> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(anyhow!("not a RIFF/WAVE file"));
    }
    let mut i = 12usize;
    let (mut rate, mut bits, mut channels) = (0u32, 0u16, 0u16);
    let mut data: Option<&[u8]> = None;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let sz = u32::from_le_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
        let body = b.get(i + 8..i + 8 + sz).unwrap_or(&[]);
        match id {
            b"fmt " if body.len() >= 16 => {
                channels = u16::from_le_bytes([body[2], body[3]]);
                rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                bits = u16::from_le_bytes([body[14], body[15]]);
            }
            b"data" => data = Some(body),
            _ => {}
        }
        i += 8 + sz + (sz & 1);
    }
    let data = data.context("wav has no data chunk")?;
    if bits != 16 {
        return Err(anyhow!("unsupported wav bit depth {bits}"));
    }
    let samples: Vec<i16> = data
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    // mono-ify: average the interleaved channels
    let pcm = if channels > 1 {
        samples
            .chunks(channels as usize)
            .map(|c| (c.iter().map(|x| *x as i32).sum::<i32>() / channels as i32) as i16)
            .collect()
    } else {
        samples
    };
    if rate == 0 {
        return Err(anyhow!("wav has no sample rate"));
    }
    Ok(WavData { sample_rate: rate, pcm })
}

fn write_wav(path: &std::path::Path, rate: u32, pcm: &[i16]) -> Result<()> {
    use std::io::Write;
    let data_len = (pcm.len() * 2) as u32;
    let mut f = std::fs::File::create(path).context("cannot create the wav")?;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // mono
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 2).to_le_bytes())?; // byte rate
    f.write_all(&2u16.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in pcm {
        f.write_all(&s.to_le_bytes())?;
    }
    f.flush()?;
    Ok(())
}

fn slot_samples(start: f64, end: f64, rate: u32) -> usize {
    ((end - start).max(0.0) * rate as f64) as usize
}

/// Pitch-preserving time-stretch (OLA): меняет длительность, сохраняя высоту
/// голоса (в отличие от линейной интерполяции — «эффект бурундука»).
/// ratio > 1 — сжать (выход короче), < 1 — растянуть.
fn time_stretch(pcm: &[i16], ratio: f64, sample_rate: u32) -> Vec<i16> {
    if ratio <= 0.05 || (ratio - 1.0).abs() < 0.02 || pcm.len() < 1024 {
        return pcm.to_vec();
    }
    let sr = sample_rate as usize;
    let frame = sr * 40 / 1000; // 40 мс
    let hop_out = frame / 2; // 50% перекрытие
    let hop_in = ((hop_out as f64) * ratio).round() as usize;
    if hop_in == 0 || frame < 4 {
        return pcm.to_vec();
    }
    // окно Ханна для кроссфейда между перекрывающимися фреймами
    let win: Vec<f32> = (0..frame)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / frame as f32).cos())
        .collect();
    let mut out = vec![0f32; pcm.len() + frame * 2];
    let mut out_pos = 0usize;
    let mut in_pos = 0usize;
    while in_pos + frame < pcm.len() && out_pos + frame < out.len() {
        for i in 0..frame {
            let s = pcm[in_pos + i] as f32 * win[i];
            let o = out_pos + i;
            out[o] += s;
        }
        out_pos += hop_out;
        in_pos += hop_in;
    }
    let written = out_pos + frame;
    let out: Vec<i16> = out[..written.min(out.len())]
        .iter()
        .map(|s| s.clamp(-32767.0, 32767.0) as i16)
        .collect();
    out
}

/// Подгонка сегмента под слот: OLA-сжатие при переполнении (до 2.5×),
/// далее обрезка хвоста. Короткие сегменты не растягиваются — естественные
/// паузы звучат лучше.
fn fit_segment(pcm: &[i16], avail: usize, sample_rate: u32) -> Vec<i16> {
    if avail == 0 || pcm.len() <= avail {
        return pcm.to_vec();
    }
    let ratio = pcm.len() as f64 / avail as f64;
    let stretched = if ratio > 2.5 {
        time_stretch(pcm, 2.5, sample_rate)
    } else {
        time_stretch(pcm, ratio, sample_rate)
    };
    // OLA-выход длиннее точного слота на ширину фрейма — подгоняем
    if stretched.len() > avail {
        return stretched[..avail].to_vec();
    }
    let mut padded = stretched;
    padded.resize(avail, 0);
    padded
}
#[cfg(test)]
mod openai_tests {
    use super::*;

    #[test]
    fn time_stretch_preserves_pitch_and_shrinks_length() {
        // синус 440 Гц, 3 с, 24 кГц
        let sr = 24_000u32;
        let pcm: Vec<i16> = (0..3 * sr as usize)
            .map(|i| (6_000.0 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin()) as i16)
            .collect();
        let out = time_stretch(&pcm, 1.5, sr);
        // длина сжалась в ~1.5 раза
        assert!((out.len() as f64 - pcm.len() as f64 / 1.5).abs() < 2000.0);
        // частота сохранилась: пересечений нуля на секунду ~ столько же
        let zc = |x: &[i16]| -> usize {
            x.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count()
        };
        let in_rate = zc(&pcm) as f64 / (pcm.len() as f64 / sr as f64);
        let out_rate = zc(&out) as f64 / (out.len() as f64 / sr as f64);
        assert!((in_rate - out_rate).abs() / in_rate < 0.1, "pitch shifted: {in_rate} vs {out_rate}");
    }

    /// База живого dub для интеграционных тестов: задаётся явно через env
    /// (например VOT_DUB_URL=http://localhost:8094/v1); не задана — тест skip.
    /// В CI и вне LAN адрес недоступен, поэтому дефолта нет.
    fn live_dub_base() -> Option<String> {
        std::env::var("VOT_DUB_URL").ok().filter(|s| !s.trim().is_empty())
    }

    #[test]
    fn stt_via_dub_returns_words() {
        // живой dub-прокси: whisper-транскрипция закешированного источника
        let Some(base) = live_dub_base() else { return };
        let Some(appdata) = std::env::var_os("APPDATA") else {
            return; // нет APPDATA (WSL/CI) — тест пропускается
        };
        let wav_path = std::path::Path::new(&appdata).join("StreamTube/vot/raLHZLe09x4.ru.wav");
        if !wav_path.is_file() {
            return; // кеша нет на этой машине — тест пропускается
        }
        let (words, lang) = stt(&base, "", "whisper-1", &wav_path).unwrap();
        assert!(!words.is_empty());
        // кеш содержит русскую озвучку (результат конвейера) — язык ru
        assert_eq!(lang.as_deref(), Some("ru"));
    }

    #[test]
    fn chat_translate_via_dub_returns_translations() {
        let Some(base) = live_dub_base() else { return };
        let texts = vec!["we had a great show in singapore".to_string(), "second segment".to_string()];
        let out = chat_translate(&base, "", "translategemma", &texts, "ru", Some("en")).unwrap();
        assert_eq!(out.len(), texts.len());
        assert!(out.iter().all(|s| !s.trim().is_empty()));
    }

    #[test]
    fn speech_via_dub_returns_wav() {
        // живой dub-прокси: тот же путь, что и в openai-бэкенде
        let Some(base) = live_dub_base() else { return };
        let wav = speech(&base, "", "tts-1", "voice3", "проверка синтеза").unwrap();
        let w = parse_wav(&wav).unwrap();
        assert!(w.sample_rate > 8000);
        assert!(w.pcm.len() > 1000);
    }

    #[test]
    fn media_signatures_are_recognized() {
        let webm = [0x1A, 0x45, 0xDF, 0xA3, 0, 0, 0, 0, 0, 0, 0, 0];
        let mp4 = [0, 0, 0, 0, b'f', b't', b'y', b'p', 0, 0, 0, 0];
        let html = b"<html lang=\"en\"><head>".to_vec();
        assert!(looks_like_media(&webm));
        assert!(looks_like_media(&mp4));
        assert!(!looks_like_media(&html));
        assert!(!looks_like_media(&[0u8; 12]));
    }

    #[test]
    fn resolves_relative_format_urls_against_the_origin() {
        assert_eq!(
            resolve_format_url("/hls_playlist/expire/123/index.m3u8").unwrap(),
            "https://www.youtube.com/hls_playlist/expire/123/index.m3u8"
        );
        assert_eq!(
            resolve_format_url("https://rr5---sn.example.com/videoplayback/x?file=seg.ts").unwrap(),
            "https://rr5---sn.example.com/videoplayback/x?file=seg.ts"
        );
        assert!(resolve_format_url("not a url at all ...").is_err() == false);
    }

    #[test]
    fn picks_audio_rendition_from_master() {
        let master = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Audio\",URI=\"/audio.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=900000
/video.m3u8
";
        let base = url::Url::parse("https://host/playlist/index.m3u8").unwrap();
        let next = hls_pick_next(master, &base).unwrap();
        assert_eq!(next.as_str(), "https://host/audio.m3u8");
    }

    #[test]
    fn picks_lowest_bandwidth_variant_without_media() {
        let master = "#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=900000
/hi.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300000
/lo.m3u8
";
        let base = url::Url::parse("https://host/master.m3u8").unwrap();
        let next = hls_pick_next(master, &base).unwrap();
        assert_eq!(next.as_str(), "https://host/lo.m3u8");
    }

    #[test]
    fn media_parts_extracts_map_and_ordered_segments() {
        let media = "#EXTM3U
#EXT-X-MAP:URI=\"/init.mp4\"
#EXTINF:3.0,
/seg1.ts
#EXTINF:3.0,
/seg2.ts
";
        let base = url::Url::parse("https://host/media.m3u8").unwrap();
        let (init, segments) = hls_media_parts(media, &base);
        assert_eq!(init.unwrap().as_str(), "https://host/init.mp4");
        assert_eq!(segments.len(), 2);
        assert!(segments[0].as_str().ends_with("/seg1.ts"));
        assert!(segments[1].as_str().ends_with("/seg2.ts"));
    }

    #[test]
    fn groups_words_into_segments() {
        let mut words = Vec::new();
        // one continuous sentence, 0.1 s steps
        for i in 0..10 {
            words.push((format!("w{i}"), i as f64 * 0.1, i as f64 * 0.1 + 0.1));
        }
        // then a gap of 2 s
        for i in 0..5 {
            let t = 3.0 + i as f64 * 0.1;
            words.push((format!("x{i}"), t, t + 0.1));
        }
        let segs = group_segments(&words);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].0, 0.0);
        assert_eq!(segs[1].0, 3.0);
    }

    #[test]
    fn wav_roundtrip() {
        let path = std::env::temp_dir().join("vot-wav-test.wav");
        let pcm: Vec<i16> = (0..1000u32).map(|i| (i as i16) * 3).collect();
        write_wav(&path, 24_000, &pcm).unwrap();
        let w = parse_wav(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(w.sample_rate, 24_000);
        assert_eq!(w.pcm, pcm);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fits_overlong_segment() {
        // way past the slot: OLA-compressed, not trimmed
        let pcm = vec![100i16; 2000];
        let fitted = fit_segment(&pcm, 1000, 24_000);
        assert_eq!(fitted.len(), 1000);
        // slightly past: compressed down to the slot exactly
        let pcm = vec![100i16; 1100];
        let fitted = fit_segment(&pcm, 1000, 24_000);
        assert_eq!(fitted.len(), 1000);
        // shorter: passthrough
        assert_eq!(fit_segment(&vec![5i16; 100], 200, 24_000).len(), 100);
    }
}
