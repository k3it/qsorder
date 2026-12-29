//! Whether recordings also reach the site through Dropbox. The site's Dropbox app reads one folder,
//! `QsoRecording` in the folder that Dropbox keeps for apps (`Dropbox\Apps\QsoRecording`), and
//! stations used it before qsorder could upload by itself.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const FOLDER: &str = "QsoRecording";
/// N1MM+ calls its folder the same. In a Dropbox, but not in the folder for apps, the site does not see it.
const N1MM: &str = "N1MM Logger+";

/// Where Dropbox tells other programs which folders it keeps:
/// <https://help.dropbox.com/installs/locate-dropbox-folder>
pub struct Dropbox {
    info: Vec<PathBuf>,
}

impl Dropbox {
    /// Dropbox on this computer.
    pub fn here() -> Self {
        let folders = if cfg!(windows) {
            [dirs::config_dir(), dirs::data_local_dir()].map(|d| d.map(|d| d.join("Dropbox")))
        } else {
            [dirs::home_dir().map(|d| d.join(".dropbox")), None]
        };
        Self { info: folders.into_iter().flatten().map(|d| d.join("info.json")).collect() }
    }

    /// For tests: `info` in place of Dropbox's own file.
    pub fn at(info: PathBuf) -> Self {
        Self { info: vec![info] }
    }

    /// Whether `path`, a file or a folder that exists, is in a folder that the site's Dropbox app reads.
    /// A strong sign, not a proof: the folder stays when a station disconnects its Dropbox from the site.
    pub fn holds(&self, path: &Path) -> bool {
        // Links are resolved on both sides: either folder may be a link to the other one.
        let Ok(path) = path.canonicalize() else { return false };
        self.shared().iter().any(|dir| path.starts_with(dir))
    }

    /// The folders that the site's app reads, as far as they exist.
    fn shared(&self) -> Vec<PathBuf> {
        let texts = self.info.iter().filter_map(|f| std::fs::read(f).ok());
        // A personal Dropbox, one of a business, or both.
        let accounts = texts.filter_map(|t| serde_json::from_slice::<Map<String, Value>>(&t).ok());
        let roots: Vec<PathBuf> =
            accounts.flat_map(|a| a.into_iter().filter_map(|(_, v)| Some(v["path"].as_str()?.into()))).collect();
        let inside = roots.iter().filter_map(|r| std::fs::read_dir(r).ok()).flatten().flatten();
        // The folder for apps is called "Apps", or that in another language.
        let apps = inside.filter(|e| !e.file_name().eq_ignore_ascii_case(N1MM)).map(|e| e.path().join(FOLDER));
        apps.filter_map(|d| d.canonicalize().ok()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_the_folder_that_the_site_reads() {
        let dir = std::env::temp_dir().join(format!("qsorder-dropbox-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let make = |p: &str| {
            let p = dir.join(p);
            std::fs::create_dir_all(&p).unwrap();
            p
        };
        let app = make("Dropbox/Apps/QsoRecording");
        let work = make("Work Dropbox/Anwendungen/QsoRecording/CQWWCW_2026");
        let others = [
            make("Dropbox/Apps/Other"),
            make("Dropbox/QsoRecording"),
            make("Dropbox/N1MM Logger+/QsoRecording"),
            make("Dropbox/Apps/QsoRecording2"),
            make("N1MM Logger+/QsoRecording"),
        ];
        let info = dir.join("info.json");
        let dropbox = Dropbox::at(info.clone());
        assert!(!dropbox.holds(&app), "no Dropbox here");
        for damaged in ["", "[]", "{ nope", r#"{ "personal": 1 }"#] {
            std::fs::write(&info, damaged).unwrap();
            assert!(!dropbox.holds(&app), "{damaged}");
        }
        let personal = json!({ "path": dir.join("Dropbox"), "host": 1, "is_team": false });
        let business = json!({ "path": dir.join("Work Dropbox"), "host": 2, "is_team": true });
        std::fs::write(&info, json!({ "personal": personal, "business": business }).to_string()).unwrap();

        let clip = app.join("W1AW.mp3");
        std::fs::write(&clip, "").unwrap();
        for inside in [&app, &make("Dropbox/Apps/QsoRecording/CQWWCW_2026"), &work, &clip] {
            assert!(dropbox.holds(inside), "{}", inside.display());
        }
        for outside in &others {
            assert!(!dropbox.holds(outside), "{}", outside.display());
        }
        assert!(!dropbox.holds(&app.join("not there")));

        // A Dropbox that is gone, with its file left behind.
        std::fs::write(&info, json!({ "personal": { "path": dir.join("gone") } }).to_string()).unwrap();
        assert!(!dropbox.holds(&app));
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn follows_links_either_way() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("qsorder-dropbox-links-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let (apps, n1mm) = (dir.join("Dropbox/Apps"), dir.join("N1MM Logger+"));
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(&n1mm).unwrap();
        let info = dir.join("info.json");
        std::fs::write(&info, json!({ "personal": { "path": dir.join("Dropbox") } }).to_string()).unwrap();
        let dropbox = Dropbox::at(info);

        // N1MM's folder is a link into the Dropbox,
        std::fs::create_dir(apps.join("QsoRecording")).unwrap();
        symlink(apps.join("QsoRecording"), n1mm.join("QsoRecording")).unwrap();
        assert!(dropbox.holds(&n1mm.join("QsoRecording")));
        // or the Dropbox's folder is a link to N1MM's.
        std::fs::remove_file(n1mm.join("QsoRecording")).unwrap();
        std::fs::remove_dir(apps.join("QsoRecording")).unwrap();
        std::fs::create_dir(n1mm.join("QsoRecording")).unwrap();
        assert!(!dropbox.holds(&n1mm.join("QsoRecording")));
        symlink(n1mm.join("QsoRecording"), apps.join("QsoRecording")).unwrap();
        assert!(dropbox.holds(&n1mm.join("QsoRecording")));
        std::fs::remove_dir_all(dir).ok();
    }
}
