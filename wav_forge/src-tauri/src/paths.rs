//! Where things live, and how file names sort.
//!
//! Port of the path helpers in `wav_merger/wav_web.py`: `natural_key`,
//! `wav_files_in_folder`, `default_folder`, `resolve_output_path` — plus the
//! repo lookup the engine uses to find the bundled ffmpeg.

use std::path::{Path, PathBuf};

/// The checkout that holds `render.sh` and `wav_merger/`: `$FULLCAST_ROOT`, else the
/// first ancestor of the running binary that has both.
pub fn repo_root() -> PathBuf {
    if let Ok(root) = std::env::var("FULLCAST_ROOT") {
        if !root.trim().is_empty() {
            return PathBuf::from(root);
        }
    }
    let mut here = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));
    if here.is_file() {
        here.pop();
    }
    for dir in here.ancestors() {
        if dir.join("render.sh").is_file() && dir.join("wav_merger").is_dir() {
            return dir.to_path_buf();
        }
    }
    here
}

/// `<repo>/output` — the fallback folder for new output files.
pub fn output_dir(root: Option<&Path>) -> PathBuf {
    let root = match root {
        Some(r) => r.to_path_buf(),
        None => repo_root(),
    };
    root.join("output")
}

/// One piece of a natural sort key: Python builds `int` for digit runs, else
/// `str.casefold()`, so `Track 2` comes before `Track 10`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyPart {
    Num(u64),
    Text(String),
}

impl Ord for KeyPart {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (KeyPart::Num(a), KeyPart::Num(b)) => a.cmp(b),
            (KeyPart::Text(a), KeyPart::Text(b)) => a.cmp(b),
            // Python compares mismatched types by raising; the split pattern makes
            // that impossible for real names. Numbers first is a stable stand-in.
            (KeyPart::Num(_), KeyPart::Text(_)) => Ordering::Less,
            (KeyPart::Text(_), KeyPart::Num(_)) => Ordering::Greater,
        }
    }
}

impl PartialOrd for KeyPart {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Split like `re.split(r"(\d+)", name)`: digit runs become numbers, everything else
/// text, lowercased.
pub fn natural_key(name: &str) -> Vec<KeyPart> {
    let mut parts = Vec::new();
    let mut digits = String::new();
    let mut text = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            if !text.is_empty() {
                parts.push(KeyPart::Text(text.to_lowercase()));
                text.clear();
            }
            digits.push(ch);
        } else {
            if !digits.is_empty() {
                parts.push(KeyPart::Num(digits.parse::<u64>().unwrap_or(u64::MAX)));
                digits.clear();
            }
            text.push(ch);
        }
    }
    if !digits.is_empty() {
        parts.push(KeyPart::Num(digits.parse::<u64>().unwrap_or(u64::MAX)));
    }
    if !text.is_empty() {
        parts.push(KeyPart::Text(text.to_lowercase()));
    }
    parts
}

fn is_wav(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
}

/// WAV files directly inside `folder` (not its subfolders), in natural order.
pub fn wav_files_in_folder(folder: &Path) -> Result<Vec<String>, String> {
    if !folder.is_dir() {
        return Err(format!("Not a folder: {}", folder.display()));
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| e.to_string())?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_wav(path))
        .collect();
    found.sort_by(|a, b| {
        let an = a.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let bn = b.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        natural_key(&an).cmp(&natural_key(&bn))
    });
    Ok(found
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect())
}

/// The folder the pickers open in: where the listed files are, else `<repo>/output`,
/// else `$HOME`.
pub fn default_folder(files: &[String]) -> PathBuf {
    for path in files {
        if let Some(parent) = Path::new(path).parent() {
            if parent.is_dir() {
                return parent.to_path_buf();
            }
        }
    }
    let out = output_dir(None);
    if out.is_dir() {
        return out;
    }
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// `resolve_output_path` from wav_web.py: a bare name goes next to the current
/// output (else the default folder), and `.wav` is added when there is no suffix.
pub fn resolve_output_path(value: &str, files: &[String], current_output: &str) -> String {
    let mut value = value.trim().trim_matches('"').to_string();
    if value.is_empty() {
        value = current_output.to_string();
    }

    let looks_pathed = Path::new(&value).is_absolute()
        || Path::new(&value)
            .parent()
            .map(|p| !p.as_os_str().is_empty())
            .unwrap_or(false);
    let mut path = if !value.is_empty() && looks_pathed {
        PathBuf::from(&value)
    } else {
        let folder = if !current_output.is_empty() {
            Path::new(current_output)
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| default_folder(files))
        } else {
            default_folder(files)
        };
        let name = if value.is_empty() { "merged_output.wav" } else { &value };
        folder.join(name)
    };
    if path.extension().is_none() {
        path.set_extension("wav");
    }
    path.to_string_lossy().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        let mut s: Vec<String> = v.iter().map(|x| x.to_string()).collect();
        s.sort_by(|a, b| natural_key(a).cmp(&natural_key(b)));
        s
    }

    #[test]
    fn natural_order_puts_10_after_9() {
        assert_eq!(
            names(&["Track 10.wav", "Track 2.wav", "track 1.wav", "Track 20.wav"]),
            vec!["track 1.wav", "Track 2.wav", "Track 10.wav", "Track 20.wav"]
        );
        assert_eq!(
            names(&["Chapter 1_10.wav", "Chapter 1_2.wav", "Chapter 1.wav"]),
            vec!["Chapter 1.wav", "Chapter 1_2.wav", "Chapter 1_10.wav"]
        );
        // case-insensitive, like str.casefold()
        assert_eq!(names(&["b.wav", "A.wav"]), vec!["A.wav", "b.wav"]);
    }

    #[test]
    fn folder_listing_is_top_level_wavs_only() {
        let dir = std::env::temp_dir().join(format!("wav-forge-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for n in ["b10.wav", "B2.WAV", "a.txt", "c.wav"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        std::fs::write(dir.join("sub").join("deep.wav"), b"x").unwrap();
        let found: Vec<String> = wav_files_in_folder(&dir)
            .unwrap()
            .into_iter()
            .map(|p| Path::new(&p).file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(found, vec!["B2.WAV", "b10.wav", "c.wav"]);
        assert!(wav_files_in_folder(&dir.join("nope")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_path_rules() {
        let dir = std::env::temp_dir().join(format!("wav-forge-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("track 1.wav");
        std::fs::write(&track, b"x").unwrap();
        let files = vec![track.to_string_lossy().to_string()];
        let current = dir.join("merged_output.wav").to_string_lossy().to_string();

        // a bare name goes next to the current output
        assert_eq!(
            PathBuf::from(resolve_output_path("book.wav", &files, &current)),
            dir.join("book.wav")
        );
        // no suffix gets .wav
        assert_eq!(
            PathBuf::from(resolve_output_path("book", &files, &current)),
            dir.join("book.wav")
        );
        // no current output: next to the first file
        assert_eq!(
            PathBuf::from(resolve_output_path("book", &files, "")),
            dir.join("book.wav")
        );
        // absolute and pathed values are taken as they are
        assert_eq!(resolve_output_path("/tmp/out/test.wav", &files, &current), "/tmp/out/test.wav");
        assert_eq!(resolve_output_path("sub/test", &files, &current), "sub/test.wav");
        // quotes and spaces around a pasted path are trimmed
        assert_eq!(
            resolve_output_path("  \"/tmp/a b/out.wav\"  ", &files, ""),
            "/tmp/a b/out.wav"
        );
        // empty value keeps the current output
        assert_eq!(resolve_output_path("", &files, &current), current);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
