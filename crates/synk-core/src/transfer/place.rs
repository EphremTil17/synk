//! Where a received file goes inside the save root: one category table and one placement rule
//! for both platforms. Platforms create the directories and resolve name collisions themselves.

use std::path::PathBuf;

use crate::sanitize::{sanitize_name, sanitize_relpath};

/// The directory folder transfers land in.
pub const FOLDERS_DIR: &str = "Folders";

/// A file's category, from its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Videos,
    Pictures,
    Documents,
    Programs,
    Compressed,
    Music,
    /// A folder transfer.
    Folders,
    /// Anything else, saved in the root itself.
    Other,
}

const TABLE: &[(Category, &[&str])] = &[
    (
        Category::Videos,
        &[
            "mp4", "mkv", "mov", "avi", "webm", "m4v", "wmv", "flv", "3gp", "mpg", "mpeg", "ts",
        ],
    ),
    (
        Category::Pictures,
        &[
            "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "bmp", "tif", "tiff", "svg",
            "avif", "dng",
        ],
    ),
    (
        Category::Documents,
        &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "odt", "ods",
            "odp", "csv", "epub",
        ],
    ),
    (
        Category::Programs,
        &[
            "exe", "msi", "msix", "appx", "apk", "bat", "cmd", "ps1", "jar",
        ],
    ),
    (
        Category::Compressed,
        &[
            "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso",
        ],
    ),
    (
        Category::Music,
        &[
            "mp3", "flac", "wav", "aac", "m4a", "ogg", "opus", "wma", "aiff", "mid",
        ],
    ),
];

impl Category {
    /// The key the UIs use (`"videos"`, ..., `"other"`).
    pub const fn key(self) -> &'static str {
        match self {
            Self::Videos => "videos",
            Self::Pictures => "pictures",
            Self::Documents => "documents",
            Self::Programs => "programs",
            Self::Compressed => "compressed",
            Self::Music => "music",
            Self::Folders => "folders",
            Self::Other => "other",
        }
    }

    /// The directory under the save root; `None` for `Other`, which goes in the root.
    pub const fn dir(self) -> Option<&'static str> {
        match self {
            Self::Videos => Some("Videos"),
            Self::Pictures => Some("Pictures"),
            Self::Documents => Some("Documents"),
            Self::Programs => Some("Programs"),
            Self::Compressed => Some("Compressed"),
            Self::Music => Some("Music"),
            Self::Folders => Some(FOLDERS_DIR),
            Self::Other => None,
        }
    }
}

/// The category of a file called `name`, from its extension, case-insensitively.
pub fn category_of(name: &str) -> Category {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return Category::Other;
    };
    if stem.is_empty() {
        return Category::Other;
    }
    let ext = ext.to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(_, exts)| exts.contains(&ext.as_str()))
        .map_or(Category::Other, |(category, _)| *category)
}

/// How a receiver sorts single files: the PC into category folders, the phone not at all. Folder
/// transfers go to `Folders/<name>/...` under both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlacementPolicy {
    /// `<Category dir>/<name>`, or `<name>` in the root for `Other`.
    #[default]
    ByCategory,
    /// `<name>` in the root, whatever its category.
    Flat,
}

/// Where a received file or directory goes, relative to the save root; every part is sanitized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// Directories from the save root down to the item's parent.
    pub dirs: Vec<String>,
    /// The file's (or directory's) own name.
    pub name: String,
    pub category: Category,
}

impl Placement {
    /// A single file under `policy`. Its category is reported either way, for icons.
    pub fn single(raw_name: &str, policy: PlacementPolicy) -> Self {
        let name = sanitize_name(raw_name);
        let category = category_of(&name);
        let dir = match policy {
            PlacementPolicy::ByCategory => category.dir(),
            PlacementPolicy::Flat => None,
        };
        Self {
            dirs: dir.map(str::to_owned).into_iter().collect(),
            name,
            category,
        }
    }

    /// A member of a folder transfer: `Folders/<folder>/<relative path>`. `folder` is the
    /// already chosen (sanitized, collision-free) folder name. An empty path (after
    /// sanitizing) is the folder itself, `Folders/<folder>`: a directory offer for it carries the
    /// folder's own modified time, or an empty folder.
    pub fn in_folder(folder: &str, raw_relpath: &str) -> Self {
        let mut parts = sanitize_relpath(raw_relpath);
        let Some(name) = parts.pop() else {
            return Self {
                dirs: vec![FOLDERS_DIR.to_owned()],
                name: folder.to_owned(),
                category: Category::Folders,
            };
        };
        let mut dirs = vec![FOLDERS_DIR.to_owned(), folder.to_owned()];
        dirs.append(&mut parts);
        Self {
            dirs,
            name,
            category: Category::Folders,
        }
    }

    /// The path relative to the save root.
    pub fn relative_path(&self) -> PathBuf {
        self.dirs.iter().chain(Some(&self.name)).collect()
    }
}

/// The first of `name`, `name (2)`, `name (3)`, ... that `taken` says is free: the folder a new
/// folder transfer goes to. Decide it once per transfer (per group key), not once per member.
pub fn free_folder_name(name: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_owned();
    }
    (2u32..=u32::MAX)
        .map(|n| format!("{name} ({n})"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A9: every extension in the contract's table, in any case; unknown ones are `Other`.
    #[test]
    fn every_listed_extension_maps_to_its_category_in_any_case() {
        let contract = [
            ("videos", "mp4 mkv mov avi webm m4v wmv flv 3gp mpg mpeg ts"),
            (
                "pictures",
                "jpg jpeg png gif webp heic heif bmp tif tiff svg avif dng",
            ),
            (
                "documents",
                "pdf doc docx xls xlsx ppt pptx txt md rtf odt ods odp csv epub",
            ),
            ("programs", "exe msi msix appx apk bat cmd ps1 jar"),
            ("compressed", "zip rar 7z tar gz tgz bz2 xz zst iso"),
            ("music", "mp3 flac wav aac m4a ogg opus wma aiff mid"),
        ];
        let mut count = 0;
        for (key, exts) in contract {
            for ext in exts.split(' ') {
                for name in [
                    format!("a.{ext}"),
                    format!("A B.{}", ext.to_ascii_uppercase()),
                ] {
                    assert_eq!(category_of(&name).key(), key, "{name}");
                }
                count += 1;
            }
        }
        assert_eq!(
            count,
            TABLE.iter().map(|(_, exts)| exts.len()).sum::<usize>()
        );
        for other in [
            "a.xyz",
            "noext",
            ".mp4",
            "a.",
            "a.mp4.part",
            "archive.tar.gz7",
        ] {
            assert_eq!(category_of(other), Category::Other, "{other}");
        }
        assert_eq!(category_of("archive.tar.gz"), Category::Compressed);
    }

    #[test]
    fn placement_puts_files_in_their_category_and_folders_under_folders() {
        let p = Placement::single("Holiday.JPG", PlacementPolicy::ByCategory);
        assert_eq!(
            p.relative_path(),
            PathBuf::from("Pictures").join("Holiday.JPG")
        );
        let p = Placement::single("notes", PlacementPolicy::ByCategory);
        assert_eq!(p.relative_path(), PathBuf::from("notes"));
        assert_eq!(p.category, Category::Other);
        let p = Placement::single("a:b.txt", PlacementPolicy::ByCategory);
        assert_eq!(
            p.relative_path(),
            PathBuf::from("Documents").join("a_b.txt")
        );

        let p = Placement::in_folder("Holiday (2)", "day 1/../../x/beach.jpg");
        assert_eq!(p.dirs, ["Folders", "Holiday (2)", "day 1", "x"]);
        assert_eq!(p.name, "beach.jpg");
        let p = Placement::in_folder("H", "../..");
        assert_eq!(
            p.relative_path(),
            PathBuf::from("Folders").join("H"),
            "the folder itself"
        );
        assert_eq!(p.category, Category::Folders);
    }

    /// A25: the phone's flat policy puts a file in the root, the PC's in its category folder,
    /// and both report the category.
    #[test]
    fn flat_placement_keeps_files_in_the_root_and_still_reports_the_category() {
        let flat = Placement::single("clip.mp4", PlacementPolicy::Flat);
        assert_eq!(flat.relative_path(), PathBuf::from("clip.mp4"));
        let sorted = Placement::single("clip.mp4", PlacementPolicy::ByCategory);
        assert_eq!(
            sorted.relative_path(),
            PathBuf::from("Videos").join("clip.mp4")
        );
        assert_eq!(
            (flat.category.key(), sorted.category.key()),
            ("videos", "videos")
        );
        assert_eq!(
            Placement::in_folder("Trip", "a/b.jpg").relative_path(),
            PathBuf::from("Folders")
                .join("Trip")
                .join("a")
                .join("b.jpg")
        );
    }

    #[test]
    fn a_taken_folder_name_gets_the_next_free_number() {
        let taken = ["Holiday", "Holiday (2)"];
        assert_eq!(
            free_folder_name("Holiday", |n| taken.contains(&n)),
            "Holiday (3)"
        );
        assert_eq!(free_folder_name("Other", |n| taken.contains(&n)), "Other");
    }
}
