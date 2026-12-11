use std::fs::{self, File};
use std::io::{BufWriter, Result as IoResult};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::ring_buffer::RingBuffer;
use anyhow::Context;

pub struct StorageManager;

impl StorageManager {
    pub fn resolve_output_folder(output_folder: &str) -> PathBuf {
        let trimmed = output_folder.trim();
        if !trimmed.is_empty() {
            PathBuf::from(trimmed)
        } else {
            #[cfg(windows)]
            {
                if let Ok(user_profile) = std::env::var("USERPROFILE") {
                    let p = PathBuf::from(user_profile).join("Videos");
                    if p.exists() {
                        return p;
                    }
                }
            }
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
    }

    pub fn finalize_temp_file(temp_path: &Path, final_path: &Path) -> anyhow::Result<()> {
        let remuxed = Self::remux(temp_path, final_path, true);
        let final_ok = Self::file_is_non_empty(final_path);

        if remuxed && final_ok {
            let _ = fs::remove_file(temp_path);
            Self::log_save("finalize_temp_file", final_path, temp_path, "remux-ok");
            return Ok(());
        }

        // The remux either failed or reported success while leaving an empty/broken
        // output. Never delete the captured temp: drop any partial output and keep
        // the raw capture as the final (renamed) file so footage is never lost.
        let _ = fs::remove_file(final_path);
        fs::rename(temp_path, final_path).context("Failed to finalize video file")?;
        Self::log_save("finalize_temp_file", final_path, temp_path, "raw-fallback");
        Ok(())
    }

    fn file_is_non_empty(path: &Path) -> bool {
        fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
    }

    /// Appends a line to a persistent save log so a failed finalize can be
    /// diagnosed after the fact, even when the UI reported nothing.
    fn log_save(step: &str, final_path: &Path, temp_path: &Path, result: &str) {
        use std::io::Write;
        let log = std::env::temp_dir().join("specter_save.log");
        let line = format!(
            "[{}] {} result={} final={} ({} bytes) temp={} exists={}\n",
            Self::format_timestamp(),
            step,
            result,
            final_path.display(),
            fs::metadata(final_path).map(|m| m.len()).unwrap_or(0),
            temp_path.display(),
            temp_path.exists(),
        );
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = f.write_all(line.as_bytes());
        }
    }

    /// Renames leftover capture `.tmp` files (from a crash or forced exit) into
    /// their playable name so a failed session is never silently discarded.
    /// Returns the number of files recovered.
    pub fn recover_orphaned_temps(output_folder: &str) -> usize {
        let folder = Self::resolve_output_folder(output_folder);
        let entries = match fs::read_dir(&folder) {
            Ok(e) => e,
            Err(_) => return 0,
        };

        let mut recovered = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !name.ends_with(".tmp") {
                continue;
            }
            if !Self::file_is_non_empty(&path) {
                let _ = fs::remove_file(&path);
                continue;
            }

            let stripped = name.trim_end_matches(".tmp");
            let mut target = folder.join(stripped);
            let mut n = 1;
            while target.exists() {
                target = folder.join(format!("{}-recovered{}", stripped, n));
                n += 1;
            }

            if fs::rename(&path, &target).is_ok() {
                Self::log_save("recover_orphan", &target, &path, "renamed");
                recovered += 1;
            }
        }
        recovered
    }

    /// Remuxes a capture container into the final MP4 without re-encoding.
    /// `keep_audio = false` drops the track entirely (used for silent recordings).
    fn remux(input: &Path, output: &Path, keep_audio: bool) -> bool {
        let mut args = vec![
            "-y",
            "-fflags",
            "+genpts",
            "-i",
            input.to_str().unwrap_or_default(),
            "-c",
            "copy",
        ];
        if !keep_audio {
            args.push("-an");
        }
        args.extend([
            "-avoid_negative_ts",
            "make_zero",
            "-movflags",
            "+faststart",
            output.to_str().unwrap_or_default(),
        ]);
        Self::run_ffmpeg(&args)
    }

    /// Finalizes recorded segments (MKV while capturing, for crash safety) into a
    /// playable file. Returns the path that was actually written: normally the
    /// MP4, but the Matroska fallback if the remux fails.
    pub fn finalize_recording(
        segments: &[PathBuf],
        final_path: &Path,
        keep_audio: bool,
    ) -> anyhow::Result<PathBuf> {
        match segments.len() {
            0 => anyhow::bail!("No recording segments to finalize"),
            1 => Self::finalize_segment(&segments[0], final_path, keep_audio),
            _ => Self::concat_segments(segments, final_path, keep_audio),
        }
    }

    fn finalize_segment(
        temp_path: &Path,
        final_path: &Path,
        keep_audio: bool,
    ) -> anyhow::Result<PathBuf> {
        if Self::remux(temp_path, final_path, keep_audio) {
            let _ = fs::remove_file(temp_path);
            return Ok(final_path.to_path_buf());
        }

        // MP4 remux failed: keep the crash-safe Matroska file instead of producing
        // an unplayable result.
        let fallback = final_path.with_extension("mkv");
        let _ = fs::remove_file(&fallback);
        fs::rename(temp_path, &fallback).context("Failed to finalize recording")?;
        Ok(fallback)
    }

    fn concat_segments(
        segments: &[PathBuf],
        final_path: &Path,
        keep_audio: bool,
    ) -> anyhow::Result<PathBuf> {
        let list_path = final_path.with_extension("concat.txt");
        let mut list = String::new();
        for segment in segments {
            // The concat demuxer needs single quotes escaped like the shell does.
            let escaped = segment.to_string_lossy().replace('\'', "'\\''");
            list.push_str(&format!("file '{}'\n", escaped));
        }
        fs::write(&list_path, list).context("Failed to write concat list")?;

        let list_arg = list_path.to_str().unwrap_or_default();
        let mut remux_args = vec![
            "-y", "-fflags", "+genpts", "-f", "concat", "-safe", "0", "-i", list_arg, "-c", "copy",
        ];
        if !keep_audio {
            remux_args.push("-an");
        }
        remux_args.extend([
            "-avoid_negative_ts",
            "make_zero",
            "-movflags",
            "+faststart",
            final_path.to_str().unwrap_or_default(),
        ]);
        let remux_ok = Self::run_ffmpeg(&remux_args);

        if remux_ok && Self::file_is_non_empty(&final_path) {
            let _ = fs::remove_file(&list_path);
            for segment in segments {
                let _ = fs::remove_file(segment);
            }
            return Ok(final_path.to_path_buf());
        }

        // The MP4 muxer may reject the stream layout; try a Matroska output, which
        // accepts anything concat can produce.
        let fallback = final_path.with_extension("mkv");
        let _ = fs::remove_file(&fallback);
        let mut mkv_args = vec![
            "-y", "-fflags", "+genpts", "-f", "concat", "-safe", "0", "-i", list_arg, "-c", "copy",
        ];
        if !keep_audio {
            mkv_args.push("-an");
        }
        mkv_args.push(fallback.to_str().unwrap_or_default());
        let mkv_ok = Self::run_ffmpeg(&mkv_args);
        let _ = fs::remove_file(&list_path);

        if mkv_ok && Self::file_is_non_empty(&fallback) {
            for segment in segments {
                let _ = fs::remove_file(segment);
            }
            return Ok(fallback);
        }

        // Last resort: keep the first segment as the result and leave the rest on
        // disk untouched so a failed concat never destroys captured footage.
        let _ = fs::remove_file(&fallback);
        fs::rename(&segments[0], &fallback).context("Failed to finalize recording")?;
        Ok(fallback)
    }

    fn run_ffmpeg(args: &[&str]) -> bool {
        #[cfg(windows)]
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        let ffmpeg_bin = crate::supervisor::ProcessSupervisor::resolve_ffmpeg_binary();
        let mut cmd = std::process::Command::new(&ffmpeg_bin);
        cmd.args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        cmd.status().map(|s| s.success()).unwrap_or(false)
    }

    pub fn save_atomic(buffer: &RingBuffer, output_folder: &str) -> anyhow::Result<String> {
        let folder = Self::resolve_output_folder(output_folder);
        fs::create_dir_all(&folder).context("Failed to create destination directory")?;

        let timestamp = Self::format_timestamp();
        let final_filename = format!("Specter_{}.mp4", timestamp);
        let final_path = folder.join(&final_filename);
        let temp_path = folder.join(format!(".Specter_{}.mp4.tmp", timestamp));

        Self::write_buffer_to_file(buffer, &temp_path)?;
        Self::finalize_temp_file(&temp_path, &final_path)?;

        Ok(final_path.to_string_lossy().to_string())
    }

    pub fn write_buffer_to_file(buffer: &RingBuffer, path: &Path) -> IoResult<()> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        buffer.save_to_writer(&mut writer)?;
        Ok(())
    }

    pub fn format_timestamp() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();

        let s = secs % 60;
        let total_min = secs / 60;
        let mi = total_min % 60;
        let total_h = total_min / 60;
        let h = total_h % 24;
        let total_days = total_h / 24;

        let (y, mo, d) = Self::days_to_ymd(total_days);
        format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", y, mo, d, h, mi, s)
    }

    fn days_to_ymd(mut days: u64) -> (u64, u64, u64) {
        days += 719468;
        let era = days / 146097;
        let doe = days % 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let mo = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if mo <= 2 { y + 1 } else { y };
        (y, mo, d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs real ffmpeg fixture at %TEMP%/specter_fixture.mp4"]
    fn test_save_real_fmp4_fixture_roundtrip() {
        let fixture = std::env::temp_dir().join("specter_fixture.mp4");
        let data = fs::read(&fixture).expect("fixture missing");

        let dir = std::env::temp_dir().join("specter_test_real_fmp4");
        let _ = fs::remove_dir_all(&dir);

        let mut buf = RingBuffer::new(50, 5);
        let now = 1_000_000.0f64;
        let mut i = 0usize;
        while i < data.len() {
            let end = (i + 65536).min(data.len());
            buf.push(&data[i..end], now + i as f64 / 1_000_000.0);
            i = end;
        }
        buf.flush_pending(now + 1.0);

        let saved = StorageManager::save_atomic(&buf, dir.to_str().unwrap()).unwrap();
        let path = PathBuf::from(&saved);
        assert!(path.exists(), "saved file missing");

        let ffprobe = "C:/Program Files/ffmpeg/bin/ffprobe.exe";
        let out = std::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=nw=1:nk=1",
            ])
            .arg(&path)
            .output()
            .expect("ffprobe failed to run");
        let dur: f64 = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0.0);
        eprintln!("roundtrip duration = {dur}");
        assert!(dur > 3.0, "expected ~4s, got {dur}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_atomic_file_saving() {
        let dir = std::env::temp_dir().join("specter_test_save");
        let mut buf = RingBuffer::new(5, 5);
        buf.init_header = b"HDR".to_vec();
        buf.assembler.init_header_ready = true;
        buf.push(b"_DATA", 1.0);

        let saved = StorageManager::save_atomic(&buf, dir.to_str().unwrap()).unwrap();
        let path = PathBuf::from(&saved);

        assert!(path.exists());
        let content = fs::read(&path).unwrap();
        assert_eq!(content, b"HDR_DATA");

        let _ = fs::remove_file(path);
        let _ = fs::remove_dir(dir);
    }

    #[test]
    fn test_finalize_single_segment_produces_output() {
        let dir = std::env::temp_dir().join("specter_test_seg_single");
        let _ = fs::create_dir_all(&dir);
        let segment = dir.join(".Specter_a_0.mp4.tmp");
        fs::write(&segment, b"DATA").unwrap();
        let final_path = dir.join("Specter_a.mp4");

        StorageManager::finalize_recording(&[segment.clone()], &final_path, true).unwrap();

        // Dummy payload cannot be remuxed to MP4, so the Matroska fallback is kept.
        let fallback = final_path.with_extension("mkv");
        assert_eq!(fs::read(&fallback).unwrap(), b"DATA");
        assert!(!segment.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finalize_multiple_segments_keeps_data_on_concat_failure() {
        let dir = std::env::temp_dir().join("specter_test_seg_multi");
        let _ = fs::create_dir_all(&dir);
        let first = dir.join(".Specter_b_0.mp4.tmp");
        let second = dir.join(".Specter_b_1.mp4.tmp");
        fs::write(&first, b"AAA").unwrap();
        fs::write(&second, b"BBB").unwrap();
        let final_path = dir.join("Specter_b.mp4");

        StorageManager::finalize_recording(&[first.clone(), second.clone()], &final_path, true)
            .unwrap();

        // Dummy payloads cannot be concatenated by FFmpeg, so the first segment is
        // kept as a Matroska file and the rest are preserved rather than deleted.
        let fallback = final_path.with_extension("mkv");
        assert_eq!(fs::read(&fallback).unwrap(), b"AAA");
        assert!(!first.exists());
        assert!(second.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_finalize_temp_file_preserves_data_on_remux_failure() {
        let dir = std::env::temp_dir().join("specter_test_temp_finalize");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let temp = dir.join(".Specter_x.mp4.tmp");
        let final_path = dir.join("Specter_x.mp4");
        fs::write(&temp, b"PAYLOAD").unwrap();

        // Dummy payload is not a valid container, so remux fails; the raw capture
        // must be renamed into place instead of being deleted.
        StorageManager::finalize_temp_file(&temp, &final_path).unwrap();

        assert!(!temp.exists(), "temp should be consumed");
        assert_eq!(fs::read(&final_path).unwrap(), b"PAYLOAD");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_recover_orphaned_temps_renames_and_drops_empty() {
        let dir = std::env::temp_dir().join("specter_test_recover_orphans");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let full = dir.join(".Specter_2026_0.mkv.tmp");
        let empty = dir.join(".Specter_2026_1.mkv.tmp");
        fs::write(&full, b"DATA").unwrap();
        fs::write(&empty, b"").unwrap();

        let recovered = StorageManager::recover_orphaned_temps(dir.to_str().unwrap());
        assert_eq!(recovered, 1);
        assert!(dir.join(".Specter_2026_0.mkv").exists());
        assert!(!full.exists());
        assert!(!empty.exists(), "empty temp should be removed");

        let _ = fs::remove_dir_all(&dir);
    }
}
