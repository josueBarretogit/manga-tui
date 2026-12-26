//! Native support for downloaded `.cbz` (comic book archive) files.
//!
//! This module discovers `.cbz` files in the downloads directory and groups them by the folder they
//! belong to, which matches the layout used by manga-tui when downloading chapters:
//! `<downloads_dir>/<manga title manga id>/<language>/<chapter>.cbz`.
//!
//! It also provides helpers to inspect a `.cbz` archive and decode its pages.
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use image::GenericImageView;
use zip::ZipArchive;

use super::manga_provider::MangaPanel;

/// A single chapter stored as a `.cbz` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbzChapter {
    /// Human readable name shown in the library, usually the file stem plus any intermediate
    /// folders (for example `English / Ch 1 ...`).
    pub title: String,
    pub path: PathBuf,
}

/// A group of `.cbz` chapters that belong together (a manga folder in the downloads directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbzGroup {
    pub name: String,
    pub path: PathBuf,
    pub chapters: Vec<CbzChapter>,
}

/// Everything needed to open the local CBZ reader on a chapter, sent from the library page to the
/// app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbzReadingRequest {
    pub group_name: String,
    pub chapters: Vec<CbzChapter>,
    pub chapter_index: usize,
}

/// An image entry inside a `.cbz` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CbzPageEntry {
    /// Name of the entry inside the zip archive.
    pub name: String,
    /// Index of the entry in the zip archive, used to read its contents.
    pub index: usize,
}

/// Metadata of an opened `.cbz` archive.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CbzArchiveInfo {
    pub pages: Vec<CbzPageEntry>,
}

#[derive(Debug, PartialEq, Eq)]
enum NaturalToken {
    Number(String),
    Text(String),
}

impl NaturalToken {
    fn cmp_token(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Number(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Number(_)) => Ordering::Greater,
        }
    }
}

fn natural_tokens(input: &str) -> Vec<NaturalToken> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&current) = chars.peek() {
        if current.is_ascii_digit() {
            let mut digits = String::new();
            while let Some(&digit) = chars.peek() {
                if digit.is_ascii_digit() {
                    digits.push(digit);
                    chars.next();
                } else {
                    break;
                }
            }

            let without_leading_zeros = digits.trim_start_matches('0');
            let normalized = if without_leading_zeros.is_empty() { "0".to_string() } else { without_leading_zeros.to_string() };
            tokens.push(NaturalToken::Number(normalized));
        } else {
            let mut text = String::new();
            while let Some(&character) = chars.peek() {
                if character.is_ascii_digit() {
                    break;
                }
                text.extend(character.to_lowercase());
                chars.next();
            }
            tokens.push(NaturalToken::Text(text));
        }
    }

    tokens
}

/// Compares two strings using a case-insensitive natural order, so `Ch 2` comes before `Ch 10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let left = natural_tokens(a);
    let right = natural_tokens(b);

    for (left_token, right_token) in left.iter().zip(right.iter()) {
        let ordering = left_token.cmp_token(right_token);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    left.len().cmp(&right.len())
}

fn file_stem_title(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn is_uuid(token: &str) -> bool {
    token.len() == 36
        && token.char_indices().all(|(index, character)| match index {
            8 | 13 | 18 | 23 => character == '-',
            _ => character.is_ascii_hexdigit(),
        })
}

fn is_ulid(token: &str) -> bool {
    if token.len() != 26 {
        return false;
    }

    let mut has_digit = false;

    let all_valid = token.chars().all(|character| {
        if character.is_ascii_digit() {
            has_digit = true;
            true
        } else {
            character.is_ascii_uppercase() && !matches!(character, 'I' | 'L' | 'O' | 'U')
        }
    });

    all_valid && has_digit
}

fn looks_like_download_id(token: &str) -> bool {
    is_uuid(token) || is_ulid(token)
}

/// Removes the trailing manga/chapter id that manga-tui appends to downloaded folder and file
/// names (for example `Spicy Milk Candy 6c3117a1-...` or `Ch 1 ... 01M7AHGX5...`).
///
/// Names that don't end with a UUID or ULID are returned trimmed but otherwise unchanged.
fn strip_trailing_id(name: &str) -> String {
    let trimmed = name.trim();

    if let Some(index) = trimmed.rfind(|character: char| character.is_whitespace()) {
        let token = trimmed[index..].trim();
        let prefix = trimmed[..index].trim_end();

        if !prefix.is_empty() && looks_like_download_id(token) {
            return prefix.to_string();
        }
    }

    trimmed.to_string()
}

fn is_cbz_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };

    if file_name.starts_with('.') {
        return false;
    }

    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("cbz"))
}

fn collect_cbz_files(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();

        if file_type.is_dir() {
            if entry.file_name() == "__MACOSX" {
                continue;
            }
            collect_cbz_files(&path, files)?;
        } else if file_type.is_file() && is_cbz_file(&path) {
            files.push(path);
        }
    }

    Ok(())
}

/// Recursively scans `directory` for `.cbz` files and groups them by the folder they belong to.
///
/// Files inside a subfolder are grouped under that subfolder's name (`<manga>/<language>/<file>.cbz`
/// becomes a group named `<manga>`). Files placed directly in `directory` are put in an `Ungrouped`
/// group. Chapters and groups are sorted naturally, so chapter 10 comes after chapter 2.
///
/// A missing directory is treated as an empty library.
pub fn scan_downloads(directory: &Path) -> std::io::Result<Vec<CbzGroup>> {
    if !directory.exists() {
        return Ok(Vec::new());
    }

    if !directory.is_dir() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} is not a directory", directory.display())));
    }

    let mut files = Vec::new();
    collect_cbz_files(directory, &mut files)?;

    let mut groups: Vec<CbzGroup> = Vec::new();
    let mut group_indexes: HashMap<String, usize> = HashMap::new();

    for file in files {
        let relative_path = file.strip_prefix(directory).unwrap_or(&file);
        let components: Vec<_> = relative_path.components().collect();
        let chapter_stem = strip_trailing_id(&file_stem_title(&file));

        let (group_path, group_name, group_key, chapter_title) = if components.len() <= 1 {
            (directory.to_path_buf(), "Ungrouped".to_string(), "\0root".to_string(), chapter_stem)
        } else {
            let group_folder = components[0].as_os_str().to_string_lossy().into_owned();
            let cleaned_group_name = strip_trailing_id(&group_folder);
            let group_name = if cleaned_group_name.is_empty() { group_folder.clone() } else { cleaned_group_name };

            let intermediate_folders: Vec<String> = components[1..components.len() - 1]
                .iter()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect();

            let chapter_title = if intermediate_folders.is_empty() {
                chapter_stem
            } else {
                format!("{} / {}", intermediate_folders.join(" / "), chapter_stem)
            };

            // Folders with the same cleaned title (for example the same manga downloaded from
            // different providers with different ids) belong to the same group.
            let group_key = format!("dir:{}", group_name.to_lowercase());

            (directory.join(&group_folder), group_name, group_key, chapter_title)
        };

        let group_index = *group_indexes.entry(group_key).or_insert_with(|| {
            groups.push(CbzGroup {
                name: group_name,
                path: group_path,
                chapters: Vec::new(),
            });
            groups.len() - 1
        });

        groups[group_index].chapters.push(CbzChapter {
            title: chapter_title,
            path: file,
        });
    }

    for group in &mut groups {
        group
            .chapters
            .sort_by(|a, b| natural_cmp(&a.title, &b.title).then_with(|| a.path.cmp(&b.path)));
    }

    groups.sort_by(|a, b| natural_cmp(&a.name, &b.name).then_with(|| a.path.cmp(&b.path)));

    Ok(groups)
}

fn is_image_entry(entry_name: &str) -> bool {
    let normalized = entry_name.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');

    if trimmed.is_empty() {
        return false;
    }

    if trimmed.split('/').any(|part| part == "__MACOSX") {
        return false;
    }

    let file_name = trimmed.rsplit('/').next().unwrap_or(trimmed);

    if file_name.is_empty() || file_name.starts_with('.') {
        return false;
    }

    let extension = Path::new(file_name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());

    matches!(
        extension.as_deref(),
        Some("jpg" | "jpeg" | "jfif" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico" | "pnm" | "tga" | "qoi" | "avif")
    )
}

/// Opens a `.cbz` archive and returns its image entries sorted in natural reading order.
pub fn open_cbz(path: &Path) -> Result<CbzArchiveInfo, Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;

    let mut pages = Vec::new();

    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;

        if entry.is_dir() {
            continue;
        }

        let name = entry.name().to_string();

        if is_image_entry(&name) {
            pages.push(CbzPageEntry { name, index });
        }
    }

    pages.sort_by(|a, b| natural_cmp(&a.name, &b.name));

    Ok(CbzArchiveInfo { pages })
}

/// Reads the raw bytes of a single page from a `.cbz` archive.
pub fn read_cbz_page(path: &Path, page: &CbzPageEntry) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;
    let mut entry = archive.by_index(page.index)?;

    let mut bytes = Vec::with_capacity(usize::try_from(entry.size()).unwrap_or(0));
    entry.read_to_end(&mut bytes)?;

    Ok(bytes)
}

/// Reads and decodes a single page from a `.cbz` archive into a [`MangaPanel`].
pub fn load_cbz_page_image(path: &Path, page: &CbzPageEntry) -> Result<MangaPanel, Box<dyn std::error::Error>> {
    let bytes = read_cbz_page(path, page)?;
    let image_decoded = image::load_from_memory(&bytes)?;
    let dimensions = image_decoded.dimensions();

    Ok(MangaPanel {
        image_decoded,
        dimensions,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use pretty_assertions::assert_eq;
    use uuid::Uuid;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    struct TempDirectory {
        path: PathBuf,
    }

    impl TempDirectory {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("manga-tui-{name}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn create_empty_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        File::create(path).unwrap();
    }

    fn write_cbz(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let file = File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        for (name, bytes) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }

        zip.finish().unwrap();
    }

    #[test]
    fn natural_comparison_sorts_numbers_as_numbers() {
        assert_eq!(Ordering::Less, natural_cmp("Ch 2", "Ch 10"));
        assert_eq!(Ordering::Less, natural_cmp("Ch 1.5", "Ch 1.10"));
        assert_eq!(Ordering::Equal, natural_cmp("Chapter One", "chapter one"));
        assert_eq!(Ordering::Less, natural_cmp("Ch 1", "Ch 1 extra"));
    }

    #[test]
    fn trailing_uuid_and_ulid_ids_are_stripped_from_names() {
        assert_eq!("Spicy Milk Candy", strip_trailing_id("Spicy Milk Candy 6c3117a1-a1f1-4318-9669-e85b91dd3f22"));
        assert_eq!("Ch 1 Vol none  Weeb central", strip_trailing_id("Ch 1 Vol none  Weeb central 01M7AHGX5W1XQNJ30ZN512MMEW"));
        assert_eq!("One Piece", strip_trailing_id("One Piece"));
        assert_eq!("Chapter 123", strip_trailing_id("Chapter 123"));
        assert_eq!("Some Manga", strip_trailing_id("  Some Manga  "));
    }

    #[test]
    fn scan_merges_folders_with_the_same_manga_title_and_hides_ids() {
        let directory = TempDirectory::new("merged-library");
        let mangadex_folder = directory
            .path
            .join("Spicy Milk Candy 6c3117a1-a1f1-4318-9669-e85b91dd3f22")
            .join("English");
        let weebcentral_folder = directory.path.join("Spicy Milk Candy 01M7AHFTKTEC13FAV4DZX2CR0P").join("English");

        create_empty_file(&mangadex_folder.join("Ch 2 Vol 1 No title NONBIRIYA 9b495cb7-7a98-4b1e-87eb-8ad36580259a.cbz"));
        create_empty_file(&weebcentral_folder.join("Ch 1 Vol none  Weeb central 01M7AHGX5W1XQNJ30ZN512MMEW.cbz"));

        let groups = scan_downloads(&directory.path).unwrap();

        assert_eq!(1, groups.len());
        assert_eq!("Spicy Milk Candy", groups[0].name);

        let chapter_titles: Vec<&str> = groups[0].chapters.iter().map(|chapter| chapter.title.as_str()).collect();
        assert_eq!(vec!["English / Ch 1 Vol none  Weeb central", "English / Ch 2 Vol 1 No title NONBIRIYA"], chapter_titles);
        assert!(groups[0].chapters[0].path.starts_with(&weebcentral_folder));
        assert!(groups[0].chapters[1].path.starts_with(&mangadex_folder));
    }

    #[test]
    fn scanning_a_missing_directory_returns_an_empty_library() {
        let directory = TempDirectory::new("missing-library");
        let missing = directory.path.join("does-not-exist");

        let groups = scan_downloads(&missing).unwrap();

        assert!(groups.is_empty());
    }

    #[test]
    fn scan_groups_cbz_files_and_sorts_them_naturally() {
        let directory = TempDirectory::new("library");
        let series_a = directory.path.join("Series A manga-id").join("English");
        let series_b = directory.path.join("Series B other-id").join("English");

        create_empty_file(&series_a.join("Ch 10.cbz"));
        create_empty_file(&series_a.join("Ch 2.cbz"));
        create_empty_file(&series_a.join("Ch 1.cbz"));
        create_empty_file(&series_a.join("Ch 2.5.cbz"));
        create_empty_file(&series_a.join("cover.jpg"));
        create_empty_file(&series_a.join("._Ch 3.cbz"));
        create_empty_file(&series_b.join("Ch 3.CBZ"));
        create_empty_file(&directory.path.join("Loose chapter.cbz"));
        create_empty_file(&directory.path.join("notes.txt"));

        let groups = scan_downloads(&directory.path).unwrap();

        let group_names: Vec<&str> = groups.iter().map(|group| group.name.as_str()).collect();
        assert_eq!(vec!["Series A manga-id", "Series B other-id", "Ungrouped"], group_names);

        let series_a_chapters: Vec<String> = groups[0].chapters.iter().map(|chapter| chapter.title.clone()).collect();
        assert_eq!(vec!["English / Ch 1", "English / Ch 2", "English / Ch 2.5", "English / Ch 10"], series_a_chapters);

        assert_eq!(1, groups[1].chapters.len());
        assert_eq!("English / Ch 3", groups[1].chapters[0].title);

        assert_eq!(1, groups[2].chapters.len());
        assert_eq!("Loose chapter", groups[2].chapters[0].title);
    }

    #[test]
    fn scan_groups_chapters_placed_directly_in_a_manga_folder() {
        let directory = TempDirectory::new("flat-manga");
        let manga_folder = directory.path.join("Some Manga");
        create_empty_file(&manga_folder.join("Ch 2.cbz"));
        create_empty_file(&manga_folder.join("Ch 1.cbz"));

        let groups = scan_downloads(&directory.path).unwrap();

        assert_eq!(1, groups.len());
        assert_eq!("Some Manga", groups[0].name);
        let chapter_titles: Vec<&str> = groups[0].chapters.iter().map(|chapter| chapter.title.as_str()).collect();
        assert_eq!(vec!["Ch 1", "Ch 2"], chapter_titles);
    }

    #[test]
    fn open_cbz_lists_only_image_entries_in_natural_order() {
        let directory = TempDirectory::new("cbz-entries");
        let cbz_path = directory.path.join("chapter.cbz");

        write_cbz(&cbz_path, &[
            ("10.png", b"ten"),
            ("2.png", b"two"),
            ("1.png", b"one"),
            ("__MACOSX/._1.png", b"junk"),
            ("._1.png", b"junk"),
            ("notes.txt", b"text"),
            ("folder/3.jpg", b"three"),
        ]);

        let archive = open_cbz(&cbz_path).unwrap();
        let names: Vec<&str> = archive.pages.iter().map(|page| page.name.as_str()).collect();

        assert_eq!(vec!["1.png", "2.png", "10.png", "folder/3.jpg"], names);
    }

    #[test]
    fn load_cbz_page_decodes_image_bytes() {
        let directory = TempDirectory::new("cbz-images");
        let cbz_path = directory.path.join("chapter.cbz");

        write_cbz(&cbz_path, &[
            ("2.jpg", include_bytes!("../../data_test/images/2.jpg")),
            ("1.jpg", include_bytes!("../../data_test/images/1.jpg")),
        ]);

        let archive = open_cbz(&cbz_path).unwrap();
        assert_eq!(2, archive.pages.len());
        assert_eq!("1.jpg", archive.pages[0].name);

        let panel = load_cbz_page_image(&cbz_path, &archive.pages[0]).unwrap();

        assert!(panel.dimensions.0 > 0);
        assert!(panel.dimensions.1 > 0);
    }
}
