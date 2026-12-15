//! Recordings on disk: `<id>.wav` audio, `<id>.json` metadata, and once
//! transcribed `<id>.transcript.json` (raw service response) plus `<id>.md`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::files;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Saved locally only.
    Recorded,
    Uploading,
    /// Uploaded; the service is still transcribing and summarising.
    Processing,
    Ready,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub id: String,
    pub started_at: String,
    pub duration_s: f64,
    pub sample_rate: u32,
    pub device: String,
    pub status: Status,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub speakers: Vec<String>,
    #[serde(default)]
    pub preview: Option<String>,
    /// Identifier returned by the configured transcription service.
    #[serde(default)]
    pub transcription_id: Option<String>,
    /// Seconds missing from TALIA's audio (e.g. the computer slept mid-recording).
    #[serde(default)]
    pub missing_s: Option<f64>,
    /// Set when this recording (segment) came from a TALIA Band session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<BandMeta>,
}

/// A TALIA Band session's part of one recording: which session it belongs to, the pain points
/// flagged with a double press, and hold-to-ask marks (`talia-band/0.1`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BandMeta {
    pub session_id: String,
    pub device_id: String,
    #[serde(default)]
    pub flags: Vec<FlagMark>,
    #[serde(default)]
    pub asks: Vec<AskMark>,
    /// The recording id the Band accepted in `finalized` (the transcription service id).
    #[serde(default)]
    pub finalized: Option<String>,
}

/// A double press while recording: "engineering, look at this".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagMark {
    /// Seconds into this recording's audio.
    pub at_s: f64,
    /// The Band's own clock (ms since `set_time`), when it sent one.
    #[serde(default)]
    pub t_ms: Option<u64>,
    /// When TALIA received it (RFC 3339, local time).
    pub wall_time: String,
    /// Context to keep around the mark (protocol §4: 60 s before, 30 s after).
    pub pre_roll_s: u32,
    pub post_roll_s: u32,
}

/// A hold-to-ask boundary. Asking an agent is not wired up yet; the marks are kept so it can be.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskMark {
    /// `start` or `end`.
    pub phase: String,
    pub at_s: f64,
    #[serde(default)]
    pub t_ms: Option<u64>,
    pub wall_time: String,
}

#[derive(Debug, Deserialize)]
pub struct Segment {
    pub start: f64,
    pub speaker: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct Transcript {
    #[serde(default)]
    pub speakers: Vec<String>,
    #[serde(default)]
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub text: String,
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// A folder TALIA creates is private (0700 on unix); one that exists keeps its permissions.
    pub fn new(dir: PathBuf) -> Result<Self> {
        files::create_private_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A sortable, filesystem-safe id for a recording that starts now.
    pub fn new_id() -> String {
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string()
    }

    /// Refuses anything but an id `new_id` makes (`YYYY-MM-DD_HH-MM-SS`). Ids arrive from the
    /// window over IPC and are joined onto the recordings folder, so `../` and friends stop here.
    pub fn check_id(id: &str) -> Result<()> {
        let ok = id.len() == 19
            && id.bytes().enumerate().all(|(i, c)| match i {
                4 | 7 | 13 | 16 => c == b'-',
                10 => c == b'_',
                _ => c.is_ascii_digit(),
            });
        if !ok {
            bail!("{id:?} is not a recording id");
        }
        Ok(())
    }

    pub fn wav_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.wav"))
    }

    pub fn markdown_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.md"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Written whole or not at all; a full disk leaves the old metadata and no temp file.
    pub fn save(&self, rec: &Recording) -> Result<()> {
        Self::check_id(&rec.id)?;
        Ok(files::replace_private(&self.meta_path(&rec.id), &serde_json::to_vec_pretty(rec)?)?)
    }

    pub fn get(&self, id: &str) -> Result<Recording> {
        Self::check_id(id)?;
        let text = fs::read_to_string(self.meta_path(id))
            .with_context(|| format!("recording {id} not found"))?;
        Ok(serde_json::from_str(&text)?)
    }

    /// Newest first.
    pub fn list(&self) -> Vec<Recording> {
        let mut out: Vec<Recording> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json")?;
                if id.starts_with('.') || id.ends_with(".transcript") {
                    return None;
                }
                self.get(id).ok()
            })
            .collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }

    pub fn save_transcript(&self, rec: &mut Recording, raw: &str) -> Result<()> {
        let transcript: Transcript = serde_json::from_str(raw).context("parsing transcript")?;
        Self::check_id(&rec.id)?;
        files::write_private(&self.dir.join(format!("{}.transcript.json", rec.id)), raw.as_bytes())?;
        files::write_private(&self.markdown_path(&rec.id), render_markdown(rec, &transcript).as_bytes())?;
        rec.status = Status::Ready;
        rec.error = None;
        rec.speakers = transcript.speakers;
        rec.preview = Some(preview(&transcript.text));
        self.save(rec)
    }

    /// Removes a recording's local audio, metadata and transcript files.
    pub fn delete(&self, id: &str) -> Result<()> {
        self.get(id)?;
        for path in [
            self.wav_path(id),
            self.markdown_path(id),
            self.dir.join(format!("{id}.transcript.json")),
            self.meta_path(id),
        ] {
            match fs::remove_file(&path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn read_markdown(&self, id: &str) -> Result<String> {
        Self::check_id(id)?;
        fs::read_to_string(self.markdown_path(id)).context("no transcript yet")
    }
}

fn preview(text: &str) -> String {
    const MAX: usize = 240;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX {
        flat
    } else {
        format!("{}…", flat.chars().take(MAX).collect::<String>())
    }
}

fn timestamp(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", total / 3600, (total / 60) % 60, total % 60)
}

/// The "Field flags" section for a TALIA Band recording with flags, else nothing.
pub fn field_flags(rec: &Recording) -> String {
    let Some(band) = rec.band.as_ref().filter(|b| !b.flags.is_empty()) else {
        return String::new();
    };
    let mut md = String::from("\n## Field flags\n\nPain points flagged on the TALIA Band (double press) for engineering.\n\n");
    for flag in &band.flags {
        let wall = chrono::DateTime::parse_from_rfc3339(&flag.wall_time)
            .map(|t| t.format("%H:%M:%S").to_string())
            .unwrap_or_else(|_| flag.wall_time.clone());
        md.push_str(&format!("- [{}] flagged at {wall}", timestamp(flag.at_s)));
        if let Some(t) = flag.t_ms {
            md.push_str(&format!(" (band t={t} ms)"));
        }
        md.push('\n');
    }
    md
}

pub fn render_markdown(rec: &Recording, transcript: &Transcript) -> String {
    let mut md = format!(
        "# Recording {}\n\n- Started: {}\n- Length: {}\n- Speakers: {}\n\n",
        rec.id,
        rec.started_at,
        timestamp(rec.duration_s),
        transcript.speakers.len().max(1),
    );
    let flags = field_flags(rec);
    if !flags.is_empty() {
        md.push_str(flags.trim_start());
        md.push('\n');
    }
    if transcript.segments.is_empty() {
        md.push_str(transcript.text.trim());
        md.push('\n');
        return md;
    }
    // Merge consecutive segments from the same speaker into one paragraph.
    let mut current: Option<(&str, f64, String)> = None;
    for seg in &transcript.segments {
        match &mut current {
            Some((speaker, _, text)) if *speaker == seg.speaker => {
                text.push(' ');
                text.push_str(seg.text.trim());
            }
            _ => {
                if let Some((speaker, start, text)) = current.take() {
                    md.push_str(&format!("**{speaker}** [{}] {text}\n\n", timestamp(start)));
                }
                current = Some((&seg.speaker, seg.start, seg.text.trim().to_string()));
            }
        }
    }
    if let Some((speaker, start, text)) = current {
        md.push_str(&format!("**{speaker}** [{}] {text}\n\n", timestamp(start)));
    }
    md
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(id: &str) -> Recording {
        Recording {
            id: id.into(),
            started_at: "2026-11-23T10:00:00-08:00".into(),
            duration_s: 75.0,
            sample_rate: 16_000,
            device: "test".into(),
            status: Status::Recorded,
            error: None,
            speakers: vec![],
            preview: None,
            transcription_id: None,
            missing_s: None,
            band: None,
        }
    }

    fn flagged(id: &str) -> Recording {
        let mut rec = recording(id);
        rec.band = Some(BandMeta {
            session_id: "session-1".into(),
            device_id: "band-3f9a1c".into(),
            flags: vec![FlagMark {
                at_s: 83.4,
                t_ms: Some(12_345),
                wall_time: "2026-12-08T10:42:13-06:00".into(),
                pre_roll_s: 60,
                post_roll_s: 30,
            }],
            asks: vec![],
            finalized: None,
        });
        rec
    }

    #[test]
    fn band_flags_land_in_metadata_and_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf()).unwrap();
        let mut rec = flagged("2026-12-08_10-41-00");
        store.save(&rec).unwrap();
        assert_eq!(store.get(&rec.id).unwrap().band, rec.band, "metadata round-trips");
        store.save_transcript(&mut rec, r#"{"speakers":[],"segments":[],"text":"A: hi"}"#).unwrap();
        let md = store.read_markdown(&rec.id).unwrap();
        assert!(md.contains("## Field flags"), "{md}");
        assert!(md.contains("- [00:01:23] flagged at 10:42:13 (band t=12345 ms)"), "{md}");
        let t: Transcript = serde_json::from_str(r#"{"speakers":[],"segments":[],"text":"x"}"#).unwrap();
        assert!(render_markdown(&rec, &t).contains("## Field flags"));
    }

    #[test]
    fn recordings_without_a_band_have_no_band_key() {
        let json = serde_json::to_string(&recording("x")).unwrap();
        assert!(!json.contains("band"), "{json}");
        assert!(field_flags(&recording("x")).is_empty());
    }

    #[test]
    fn lists_newest_first_and_skips_transcripts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf()).unwrap();
        store.save(&recording("2026-11-23_10-00-00")).unwrap();
        let mut later = recording("2026-11-23_11-00-00");
        store.save(&later).unwrap();
        let raw = r#"{"speakers":["SPEAKER_0"],"segments":[],"text":"hello there"}"#;
        store.save_transcript(&mut later, raw).unwrap();

        let ids: Vec<_> = store.list().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec!["2026-11-23_11-00-00", "2026-11-23_10-00-00"]);
        let reloaded = store.get("2026-11-23_11-00-00").unwrap();
        assert_eq!(reloaded.status, Status::Ready);
        assert_eq!(reloaded.preview.as_deref(), Some("hello there"));
    }

    #[test]
    fn delete_removes_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf()).unwrap();
        let mut rec = recording("2026-11-24_09-00-00");
        fs::write(store.wav_path(&rec.id), b"RIFF").unwrap();
        store.save(&rec).unwrap();
        store
            .save_transcript(&mut rec, r#"{"speakers":[],"segments":[],"text":"hi"}"#)
            .unwrap();
        store.delete(&rec.id).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(store.delete(&rec.id).is_err(), "unknown id");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_failed_save_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().to_path_buf()).unwrap();
        let rec = recording("2026-11-25_06-00-00");
        store.save(&rec).unwrap();
        // Simulate a full disk by pointing the store at a read-only directory.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let failed = store.save(&rec);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed.is_err());
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names.len(), 1, "only the earlier metadata remains: {names:?}");
        assert_eq!(store.get(&rec.id).unwrap().id, rec.id, "the earlier entry is still listed");
    }

    #[test]
    fn ids_from_the_window_must_be_recording_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("rec")).unwrap();
        assert!(Store::check_id(&Store::new_id()).is_ok());
        assert!(Store::check_id("2026-12-08_10-41-00").is_ok());
        for bad in [
            "",
            "../config",
            "../../.ssh/id_ed25519",
            "2026-12-08_10-41-00/../../x",
            "/etc/passwd",
            "2026-12-08_10-41-0",
            "2026-12-08_10-41-000",
            "2026-12-08T10:41:00",
            "2026-12-08_10-41-0a",
            "..\\..\\x",
        ] {
            assert!(Store::check_id(bad).is_err(), "{bad}");
            assert!(store.get(bad).is_err() && store.delete(bad).is_err() && store.read_markdown(bad).is_err(), "{bad}");
        }
        fs::write(dir.path().join("secret.json"), "{}").unwrap();
        assert!(store.get("../secret").unwrap_err().to_string().contains("not a recording id"));
    }

    #[test]
    #[cfg(unix)]
    fn recordings_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("TALIA")).unwrap();
        assert_eq!(mode(store.dir()), 0o700);
        let mut rec = recording("2026-12-08_10-41-00");
        store.save(&rec).unwrap();
        store.save_transcript(&mut rec, r#"{"speakers":[],"segments":[],"text":"hi"}"#).unwrap();
        for entry in fs::read_dir(store.dir()).unwrap().flatten() {
            assert_eq!(mode(&entry.path()), 0o600, "{:?}", entry.file_name());
        }
    }

    #[test]
    fn markdown_merges_speaker_turns() {
        let transcript: Transcript = serde_json::from_str(
            r#"{"speakers":["A","B"],"text":"","segments":[
                {"start":0,"end":2,"speaker":"A","text":"Hi."},
                {"start":2,"end":4,"speaker":"A","text":"Ready?"},
                {"start":65,"end":70,"speaker":"B","text":"Yes."}]}"#,
        )
        .unwrap();
        let md = render_markdown(&recording("x"), &transcript);
        assert!(md.contains("**A** [00:00:00] Hi. Ready?"));
        assert!(md.contains("**B** [00:01:05] Yes."));
    }
}
