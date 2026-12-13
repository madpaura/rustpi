//! The sidebar: favourite folders in the home folder and the locations (volumes) of the
//! system, plus the home folder layout created on first use.

use alloc::string::String;
use alloc::vec::Vec;

use files_core::path::join;
use vibe_rt::fs;
use vibe_ui::{Icon, ListModel, Row, Tone};

/// Where the user's files live (on the persistent disk).
pub const HOME: &str = "/data/home";

/// Folders created in a new home folder (and shown as favourites).
pub const STANDARD: [(&str, Icon); 4] = [
    ("Documents", Icon::FileText),
    ("Downloads", Icon::Download),
    ("Pictures", Icon::Image),
    ("Music", Icon::Volume),
];

/// Creates `/data/home` and its standard folders if the data disk is there and they are
/// missing. Returns whether the home folder exists afterwards.
pub fn ensure_home() -> bool {
    if fs::metadata(HOME).is_ok_and(|m| m.is_dir()) {
        return true;
    }
    if !fs::metadata("/data").is_ok_and(|m| m.is_dir() && !m.read_only()) {
        return false;
    }
    if fs::create_dir_all(HOME).is_err() {
        return false;
    }
    for (name, _) in STANDARD {
        let _ = fs::create_dir(&join(HOME, name));
    }
    vibe_rt::println!("files: created the home folder {}", HOME);
    true
}

pub struct Place {
    pub name: String,
    pub icon: Icon,
    pub path: String,
    pub available: bool,
    /// A USB disk's volume (`/media/NAME`): can be ejected.
    pub removable: bool,
}

impl Place {
    fn new(name: &str, icon: Icon, path: String, available: bool) -> Place {
        Place {
            name: String::from(name),
            icon,
            path,
            available,
            removable: false,
        }
    }
}

/// The removable volumes mounted now (`/media/NAME`), by name.
pub fn media() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(fs::MEDIA)
        .map(|rd| rd.filter_map(|e| e.ok()).map(|e| e.name).collect())
        .unwrap_or_default();
    v.sort_by_key(|n| n.to_lowercase());
    v
}

/// The removable volume `path` is on (`/media/NAME`), if any.
pub fn volume_of(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(fs::MEDIA)?.strip_prefix('/')?;
    let name_len = rest.find('/').unwrap_or(rest.len());
    (name_len > 0).then(|| &path[..fs::MEDIA.len() + 1 + name_len])
}

/// A sidebar section.
pub struct Places(pub Vec<Place>);

impl Places {
    pub fn favourites(home: bool) -> Places {
        let mut v = Vec::new();
        v.push(Place::new("Home", Icon::Home, String::from(HOME), home));
        for (name, icon) in STANDARD {
            let path = join(HOME, name);
            let ok = home && fs::exists(&path);
            v.push(Place::new(name, icon, path, ok));
        }
        Places(v)
    }

    /// The data disk, then each USB disk's volume, then the system's folders.
    pub fn locations(data: bool) -> Places {
        let mut v = Vec::from([Place::new("Data disk", Icon::Memory, String::from("/data"), data)]);
        for name in media() {
            let mut p = Place::new(&name, Icon::Usb, join(fs::MEDIA, &name), true);
            p.removable = true;
            v.push(p);
        }
        v.push(Place::new("System", Icon::Cpu, String::from("/"), true));
        v.push(Place::new("Programs", Icon::Terminal, String::from("/bin"), true));
        Places(v)
    }

    pub fn index_of(&self, path: &str) -> Option<usize> {
        self.0.iter().position(|p| p.path == path)
    }
}

impl ListModel for Places {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let p = &self.0[index];
        let tone = if p.available { Tone::Normal } else { Tone::Dim };
        row.icon(p.icon, Tone::Dim).cell_tone(&p.name, tone);
    }
}
