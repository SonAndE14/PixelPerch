//! Pictures from a folder of the user's, shown as one more section beside
//! the services' ones: which files can be used, and a name for each.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::sources::Picture;

/// The endings that may be pictures (WIC decides whether one opens).
pub const EXTENSIONS: [&str; 8] = ["jpg", "jpeg", "png", "bmp", "gif", "tif", "tiff", "webp"];

/// Maximum number of local pictures decoded and shown in the Wallpapers tab.
pub const SHOWN_LIMIT: usize = 60;

/// What a local picture's name starts with.
const PREFIX: &str = "file-";

/// A stable name for a file, safe as part of a path: its full path, size,
/// and modified time hashed so switching folders or replacing a file gives a
/// new id.
fn id_from_meta(path: &Path, meta: &std::fs::Metadata) -> String {
    // FNV-1a, 64 bits: short, and the same on every run.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    feed(path.as_os_str().as_encoded_bytes());
    feed(&[0]);
    feed(&meta.len().to_le_bytes());
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0u128, |d| d.as_nanos());
    feed(&mtime.to_le_bytes());
    format!("{PREFIX}{h:016x}")
}

/// A stable name for a file on disk, or `None` if its metadata cannot be read.
pub fn id_of(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    Some(id_from_meta(path, &meta))
}

/// Whether `id` names one of the folder's pictures.
pub fn is_local(id: &str) -> bool {
    id.strip_prefix(PREFIX).is_some_and(|h| h.len() == 16 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_picture_path(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// The folder's pictures with their paths, sorted by name, in a single pass.
/// When `limit` is given, at most that many are returned.
pub fn list_with_paths(dir: &Path, limit: Option<usize>) -> Vec<(Picture, PathBuf)> {
    let mut entries: Vec<(String, PathBuf, std::fs::Metadata)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !is_picture_path(&p) {
                return None;
            }
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            let title = p.file_name()?.to_str()?.to_string();
            Some((title, p, meta))
        })
        .collect();
    entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    if let Some(max) = limit {
        entries.truncate(max);
    }
    entries
        .into_iter()
        .map(|(title, p, meta)| {
            let id = id_from_meta(&p, &meta);
            (Picture { id, title }, p)
        })
        .collect()
}

/// The folder's pictures, by name.
pub fn list(dir: &Path) -> Vec<Picture> {
    list_with_paths(dir, None).into_iter().map(|(p, _)| p).collect()
}

/// The file `id` names now, if it is still there.
pub fn path_of(dir: &Path, id: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find_map(|e| {
            let p = e.path();
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            (id_from_meta(&p, &meta) == id).then_some(p)
        })
}

/// What local picture `id` is, as bytes; it is cut to the screen elsewhere.
pub fn read(dir: &Path, id: &str) -> Result<Vec<u8>, String> {
    let path = path_of(dir, id).ok_or_else(|| k!("Couldn't open the picture").to_string())?;
    std::fs::read(&path).map_err(|e| {
        crate::log::debug(&format!("reading {} failed: {e}", path.display()));
        k!("Couldn't open the picture").to_string()
    })
}

/// Which local picture a cut file of ours shows (`<id>_<w>x<h>.jpg`).
pub fn id_of_file(name: &str) -> Option<&str> {
    let id = name.strip_suffix(".jpg")?.rsplit_once('_')?.0;
    is_local(id).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pixelperch-folder-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pictures_are_listed_by_name_and_others_left_out() {
        let dir = temp("list");
        for name in ["b.png", "a.JPG", "notes.txt", "c.webp"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        std::fs::create_dir(dir.join("d.jpg")).unwrap();
        let got: Vec<String> = list(&dir).into_iter().map(|p| p.title).collect();
        assert_eq!(got, ["a.JPG", "b.png", "c.webp"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_id_leads_back_to_its_file_and_stays_the_same() {
        let dir = temp("id");
        let file = dir.join("holiday.jpg");
        std::fs::write(&file, "x").unwrap();
        let id = id_of(&file).unwrap();
        assert_eq!(Some(id.clone()), id_of(&file));
        assert!(is_local(&id) && !is_local("OHR.A_1") && !is_local("file-xyz"));
        assert_eq!(path_of(&dir, &id).unwrap(), file);
        let other = dir.join("other.jpg");
        std::fs::write(&other, "x").unwrap();
        assert_ne!(id_of(&other).unwrap(), id);
        // Replacing the file changes its id so stale cached cuts are not reused.
        std::fs::write(&file, "longer-replacement").unwrap();
        assert_ne!(id_of(&file).unwrap(), id);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn same_filename_in_two_folders_gets_different_ids() {
        let dir_a = temp("same-a");
        let dir_b = temp("same-b");
        let file_a = dir_a.join("1.jpg");
        let file_b = dir_b.join("1.jpg");
        std::fs::write(&file_a, "identical").unwrap();
        std::fs::write(&file_b, "identical").unwrap();
        assert_ne!(id_of(&file_a).unwrap(), id_of(&file_b).unwrap());
        std::fs::remove_dir_all(&dir_a).unwrap();
        std::fs::remove_dir_all(&dir_b).unwrap();
    }

    #[test]
    fn list_with_paths_limits_shown_pictures_while_list_keeps_all() {
        let dir = temp("limit");
        for i in 0..5 {
            std::fs::write(dir.join(format!("{i}.jpg")), "x").unwrap();
        }
        let limited = list_with_paths(&dir, Some(3));
        assert_eq!(limited.len(), 3);
        assert_eq!(limited[0].0.title, "0.jpg");
        assert_eq!(limited[0].1, dir.join("0.jpg"));
        assert_eq!(list(&dir).len(), 5);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cut_file_of_ours_says_which_picture_it_was() {
        let dir = temp("cut");
        let file = dir.join("holiday.jpg");
        std::fs::write(&file, "x").unwrap();
        let id = id_of(&file).unwrap();
        assert_eq!(id_of_file(&format!("{id}_1920x1080.jpg")), Some(id.as_str()));
        for other in ["yours-1-0.jpg", "OHR.A_1_1920x1080.jpg", "file-0123_1x1.jpg"] {
            assert_eq!(id_of_file(other), None, "{other}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
