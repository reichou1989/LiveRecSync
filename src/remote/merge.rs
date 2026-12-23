//! Ordered TS verification and lossless MP4 packaging with container + copy-mode checks.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::models::StreamFingerprint;

#[derive(Clone, Debug)]
pub struct MergeSegment {
    pub global_seq: u32,
    pub path: PathBuf,
    pub duration_sec: f64,
    pub fingerprint: StreamFingerprint,
}

#[derive(Clone, Debug)]
pub struct ProbeInfo {
    pub duration_sec: f64,
    pub fingerprint: StreamFingerprint,
    pub has_video: bool,
    pub has_audio: bool,
}

#[derive(Clone, Debug)]
pub struct MergedGroup {
    pub output_path: PathBuf,
    pub size_bytes: u64,
    pub duration_sec: f64,
    pub part: u32,
}

pub async fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("打开文件失败 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub async fn probe_media(ffprobe: &Path, path: &Path) -> Result<ProbeInfo, String> {
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name,profile,width,height,pix_fmt,sample_rate,channels",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .await
        .map_err(|e| format!("运行 ffprobe 失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe 无法读取 {}：{}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim().chars().take(400).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe JSON 无效：{e}"))?;
    let duration = v
        .pointer("/format/duration")
        .and_then(|x| x.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let mut fp = StreamFingerprint::default();
    let mut has_video = false;
    let mut has_audio = false;
    if let Some(streams) = v.get("streams").and_then(|s| s.as_array()) {
        for st in streams {
            let ty = st.get("codec_type").and_then(|x| x.as_str()).unwrap_or("");
            if ty == "video" && !has_video {
                has_video = true;
                fp.video_codec = strval(st, "codec_name");
                fp.video_profile = strval(st, "profile");
                fp.width = st.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                fp.height = st.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                fp.pix_fmt = strval(st, "pix_fmt");
            } else if ty == "audio" && !has_audio {
                has_audio = true;
                fp.audio_codec = strval(st, "codec_name");
                fp.audio_profile = strval(st, "profile");
                fp.sample_rate = st
                    .get("sample_rate")
                    .map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string()))
                    .unwrap_or_default();
                fp.channels = st.get("channels").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            }
        }
    }
    if duration <= 0.0 {
        return Err("媒体时长为 0".into());
    }
    if !has_video && !has_audio {
        return Err("媒体不包含可识别的音视频流".into());
    }
    Ok(ProbeInfo { duration_sec: duration, fingerprint: fp, has_video, has_audio })
}

pub async fn verify_ts(
    ffprobe: &Path,
    path: &Path,
    expected_size: u64,
    expected_sha256: &str,
    expected_fingerprint: &StreamFingerprint,
    expected_duration: f64,
) -> Result<ProbeInfo, String> {
    let meta = tokio::fs::metadata(path).await.map_err(|e| format!("读取分段文件失败：{e}"))?;
    if meta.len() != expected_size {
        return Err(format!("分段大小不一致：本地 {}，远端 {}", meta.len(), expected_size));
    }
    let sha = sha256_file(path).await?;
    if !sha.eq_ignore_ascii_case(expected_sha256) {
        return Err("分段 SHA-256 校验不一致".into());
    }
    let info = probe_media(ffprobe, path).await?;
    if info.fingerprint != *expected_fingerprint {
        return Err("分段流指纹与 Agent 元数据不一致".into());
    }
    if (info.duration_sec - expected_duration).abs() > 2.5 {
        return Err(format!(
            "分段时长不一致：ffprobe {:.3}s，Agent {:.3}s",
            info.duration_sec, expected_duration
        ));
    }
    Ok(info)
}

#[allow(clippy::too_many_arguments)]
pub async fn merge_group(
    ffmpeg: &Path,
    ffprobe: &Path,
    staging_dir: &Path,
    archive_dir: &Path,
    file_prefix: &str,
    part: u32,
    segments: &[MergeSegment],
    verify_timeout_cap_secs: u64,
) -> Result<MergedGroup, String> {
    if segments.is_empty() {
        return Err("待合并分段为空".into());
    }
    let mut sorted = segments.to_vec();
    sorted.sort_by_key(|s| s.global_seq);
    for pair in sorted.windows(2) {
        if pair[1].global_seq != pair[0].global_seq + 1 {
            return Err(format!(
                "待合并 TS 序号不连续：{} -> {}",
                pair[0].global_seq, pair[1].global_seq
            ));
        }
    }
    let first_fp = &sorted[0].fingerprint;
    let mut expected_duration = 0.0;
    for seg in &sorted {
        if &seg.fingerprint != first_fp {
            return Err("待合并组内流指纹不一致，拒绝混拼".into());
        }
        let info = probe_media(ffprobe, &seg.path).await?;
        if info.fingerprint != seg.fingerprint {
            return Err(format!("分段 {} 流指纹发生变化，拒绝合并", seg.global_seq));
        }
        if (info.duration_sec - seg.duration_sec).abs() > 2.5 {
            return Err(format!(
                "分段 {} 时长校验失败：{:.3}s vs {:.3}s",
                seg.global_seq, info.duration_sec, seg.duration_sec
            ));
        }
        expected_duration += info.duration_sec;
    }
    tokio::fs::create_dir_all(staging_dir)
        .await
        .map_err(|e| format!("创建暂存目录失败：{e}"))?;
    tokio::fs::create_dir_all(archive_dir)
        .await
        .map_err(|e| format!("创建归档目录失败：{e}"))?;
    let list_path = staging_dir.join(format!("concat-{part:03}.txt"));
    let temp_mp4 = staging_dir.join(format!("part-{part:03}.tmp.mp4"));
    let final_path = archive_dir.join(format!("{file_prefix}_{part:03}.mp4"));
    if final_path.exists() {
        return Err(format!("目标 MP4 已存在，拒绝覆盖：{}", final_path.display()));
    }
    let mut list = String::new();
    for seg in &sorted {
        let escaped = seg.path.display().to_string().replace('\'', "'\\''");
        list.push_str(&format!("file '{}'\n", escaped));
    }
    tokio::fs::write(&list_path, list)
        .await
        .map_err(|e| format!("写入 concat 列表失败：{e}"))?;
    let _ = tokio::fs::remove_file(&temp_mp4).await;

    let mut merge_cmd = Command::new(ffmpeg);
    merge_cmd
        .args([
            "-hide_banner",
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
        ])
        .arg(&list_path)
        .args([
            "-map",
            "0:v?",
            "-map",
            "0:a?",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ])
        .arg(&temp_mp4)
        .stdin(Stdio::null());
    let merge_out = tokio::time::timeout(Duration::from_secs(600), merge_cmd.output())
        .await
        .map_err(|_| "合并 MP4 超时".to_string())?
        .map_err(|e| format!("启动 FFmpeg 合并失败：{e}"))?;
    if !merge_out.status.success() {
        let _ = tokio::fs::remove_file(&temp_mp4).await;
        return Err(format!(
            "合并 MP4 失败：{}",
            String::from_utf8_lossy(&merge_out.stderr).trim().chars().take(500).collect::<String>()
        ));
    }
    let check = match probe_media(ffprobe, &temp_mp4).await {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp_mp4).await;
            return Err(format!("合并结果无法通过 ffprobe：{e}"));
        }
    };
    let tol = (expected_duration * 0.005).max(3.0);
    if (check.duration_sec - expected_duration).abs() > tol {
        let _ = tokio::fs::remove_file(&temp_mp4).await;
        return Err(format!(
            "合并结果时长偏差过大：期望 {:.2}s，实际 {:.2}s",
            expected_duration, check.duration_sec
        ));
    }
    if check.fingerprint != *first_fp {
        let _ = tokio::fs::remove_file(&temp_mp4).await;
        return Err("合并结果的流指纹与原分段不一致".into());
    }

    // Validate every packet/timestamp by remuxing the complete MP4 to the null muxer in stream
    // copy mode. This reads the whole container but performs no video/audio decoding, so a
    // 30-minute 1080p merge costs seconds and negligible CPU instead of a full software decode.
    let verify_timeout = (expected_duration.max(60.0) as u64)
        .saturating_mul(2)
        .saturating_add(120)
        .min(verify_timeout_cap_secs.max(120));
    let verify_out = tokio::time::timeout(
        Duration::from_secs(verify_timeout),
        Command::new(ffmpeg)
            .args(["-hide_banner", "-nostdin", "-v", "error", "-xerror", "-i"])
            .arg(&temp_mp4)
            .args(["-map", "0:v?", "-map", "0:a?", "-c", "copy", "-f", "null", "-"])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .map_err(|_| "合并结果封装校验超时".to_string())?
    .map_err(|e| format!("启动封装校验失败：{e}"))?;
    let verify_err = String::from_utf8_lossy(&verify_out.stderr).trim().to_string();
    if !verify_out.status.success() || !verify_err.is_empty() {
        let _ = tokio::fs::remove_file(&temp_mp4).await;
        return Err(format!(
            "合并结果封装校验失败：{}",
            verify_err.chars().take(500).collect::<String>()
        ));
    }
    {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .open(&temp_mp4)
            .map_err(|e| format!("打开临时 MP4 刷盘失败：{e}"))?;
        f.sync_all().ok();
    }
    tokio::fs::rename(&temp_mp4, &final_path)
        .await
        .map_err(|e| format!("原子移动 MP4 到归档目录失败：{e}"))?;
    let size_bytes = tokio::fs::metadata(&final_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let _ = tokio::fs::remove_file(&list_path).await;
    Ok(MergedGroup {
        output_path: final_path,
        size_bytes,
        duration_sec: check.duration_sec,
        part,
    })
}

fn strval(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}
