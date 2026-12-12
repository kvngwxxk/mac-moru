use super::markdown;
use super::strings::strings;
use super::structured::{self, Kind};
use moru_reader::{Document, Encoding, Page, PAGE_BYTES};
use objc2::rc::Retained;
use objc2_foundation::{ns_string, NSURL};
use objc2_uniform_type_identifiers::{
    UTType, UTTypeAudiovisualContent, UTTypeCompositeContent, UTTypeImage, UTTypePDF, UTTypeRTF,
};
use std::io;
use std::path::Path;
use std::time::SystemTime;

#[derive(Copy, Clone, Eq, PartialEq)]
#[repr(isize)]
pub(super) enum Mode {
    Preview,
    Text,
    Hex,
}

pub(super) enum Rendered {
    Markdown(String),
    Data(Kind, String),
}

impl Rendered {
    pub fn html(&self, allow_remote_images: bool) -> String {
        match self {
            Self::Markdown(source) => markdown::render_html(source, allow_remote_images),
            Self::Data(kind, source) => structured::render_html(*kind, source),
        }
    }

    /// The status line's name for what the preview shows.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Markdown(_) => strings().markdown,
            Self::Data(kind, _) => kind.label(),
        }
    }
}

pub(super) struct OpenFile {
    pub url: Retained<NSURL>,
    document: Document,
    pub page: Page,
    /// 1-based number of the line the current page starts in, counted from the file start.
    pub first_line: u64,
    /// A byte offset and the newlines before it, so paging counts only the bytes in between.
    line_mark: (u64, u64),
    pub encoding: Option<Encoding>,
    /// What detection found, and what the user picked from View > Text Encoding instead.
    detected: Option<Encoding>,
    chosen: Option<Encoding>,
    /// Whole-file source for the rendered preview: markdown, JSON, XML, YAML, CSV or TSV.
    pub rendered: Option<Rendered>,
    /// Size and modification time when read, to notice later changes on disk.
    stamp: Option<(u64, SystemTime)>,
    /// Byte offset of the last match `find` moved to, and the search it answered.
    last_match: Option<u64>,
    last_search: (String, bool),
}

impl OpenFile {
    pub fn open(url: Retained<NSURL>) -> io::Result<Self> {
        let path = url.to_file_path().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, strings().local_path_required)
        })?;
        let stamp = stamp(&path);
        let mut document = Document::open(&path)?;
        let page = document.read_page(0)?;
        let encoding = Encoding::detect(&page);
        let data = url
            .pathExtension()
            .and_then(|e| Kind::for_extension(&e.to_string()));
        let rendered = if is_markdown(&url) {
            markdown::read_source(&path).map(Rendered::Markdown)
        } else {
            data.and_then(|kind| Some(Rendered::Data(kind, markdown::read_source(&path)?)))
        };
        Ok(Self {
            url,
            document,
            page,
            first_line: 1,
            line_mark: (0, 0),
            encoding,
            detected: encoding,
            chosen: None,
            rendered,
            stamp,
            last_match: None,
            last_search: (String::new(), false),
        })
    }

    /// Reads the text as `encoding`, or as detected when `None`.
    pub fn choose_encoding(&mut self, encoding: Option<Encoding>) {
        self.chosen = encoding;
        self.encoding = encoding.or(self.detected);
        // The line break bytes may differ in the new encoding.
        self.line_mark = (0, 0);
        if let Ok(before) = self.lines_before(self.page.offset()) {
            self.first_line = before + 1;
        }
    }

    /// Moves to the page holding the start of 1-based `line` and returns that byte offset.
    pub fn go_to_line(&mut self, line: u64) -> io::Result<Option<u64>> {
        let (newline, align) = self.newline();
        let Some(at) = self.document.line_start(line, &newline, align)? else {
            return Ok(None);
        };
        self.go_to(at.min(self.byte_len().saturating_sub(1)) / PAGE_BYTES as u64 + 1)?;
        Ok(Some(at))
    }

    /// Newlines before `offset`, counted from the last place counted. Files that are not text
    /// have no lines, so they are not scanned.
    fn lines_before(&mut self, offset: u64) -> io::Result<u64> {
        if self.encoding.is_none() {
            return Ok(0);
        }
        let (newline, align) = self.newline();
        let (at, lines) = self.line_mark;
        let count = if offset >= at {
            lines + self.document.count_newlines(at, offset, &newline, align)?
        } else {
            lines - self.document.count_newlines(offset, at, &newline, align)?
        };
        self.line_mark = (offset, count);
        Ok(count)
    }

    /// The line break as the file stores it, and the step its characters start on.
    fn newline(&self) -> (Vec<u8>, u64) {
        match self.encoding {
            Some(e @ (Encoding::Utf16Le | Encoding::Utf16Be)) => (e.encode("\n"), 2),
            Some(e) => (e.encode("\n"), 1),
            None => (b"\n".to_vec(), 1),
        }
    }

    pub fn chosen_encoding(&self) -> Option<Encoding> {
        self.chosen
    }

    /// True when the file on disk differs from what was read; a vanished file counts as unchanged.
    pub fn changed_on_disk(&self) -> bool {
        let now = self.url.to_file_path().as_deref().and_then(stamp);
        now.is_some() && now != self.stamp
    }

    pub fn initial_mode(&self, markdown_preview: bool) -> Mode {
        match &self.rendered {
            Some(Rendered::Markdown(_)) if markdown_preview => return Mode::Preview,
            // Structured data is what the preview is for; the text view keeps it as written.
            Some(Rendered::Data(..)) => return Mode::Preview,
            _ => {}
        }
        if self.byte_len() > 0 && self.file_type().as_deref().is_some_and(prefers_preview) {
            Mode::Preview
        } else if self.encoding.is_some() {
            Mode::Text
        } else {
            Mode::Hex
        }
    }

    /// Finder's name for the file's kind, such as "PDF document", in the system language.
    pub fn kind_name(&self) -> Option<String> {
        Some(self.file_type()?.localizedDescription()?.to_string())
    }

    /// The preview Moru draws itself rather than through Quick Look, which draws in another
    /// process where file drops never reach the window.
    pub fn native_preview(&self) -> Option<Native> {
        let file_type = self.file_type()?;
        // Framework constants available from the app's minimum target, macOS 11.
        let (pdf, image) = unsafe { (UTTypePDF, UTTypeImage) };
        if file_type.conformsToType(pdf) {
            Some(Native::Pdf)
        } else if file_type.conformsToType(image) {
            Some(Native::Image)
        } else {
            None
        }
    }

    fn file_type(&self) -> Option<Retained<UTType>> {
        UTType::typeWithFilenameExtension(&*self.url.pathExtension()?)
    }

    /// Moves to the page holding the next (or previous) match of `query` anywhere in the file and
    /// returns the match's byte offset. A new search, or a page the user moved to, starts afresh.
    pub fn find(
        &mut self,
        query: &str,
        forward: bool,
        ignore_case: bool,
    ) -> io::Result<Option<u64>> {
        let search = (query.to_owned(), ignore_case);
        let page = self.page.offset()..self.page.offset() + self.page.bytes().len() as u64;
        if search != self.last_search || !self.last_match.is_some_and(|at| page.contains(&at)) {
            self.last_match = None;
        }
        self.last_search = search;
        let needle = self.encoding.unwrap_or(Encoding::Utf8).encode(query);
        let from = match (self.last_match, forward) {
            (Some(at), true) => at + 1,
            (Some(at), false) => at,
            (None, true) => page.start,
            (None, false) => page.end,
        };
        let Some(at) = self.document.find(&needle, from, forward, ignore_case)? else {
            return Ok(None);
        };
        self.go_to(at / PAGE_BYTES as u64 + 1)?;
        self.last_match = Some(at);
        Ok(Some(at))
    }

    pub fn byte_len(&self) -> u64 {
        self.document.byte_len()
    }

    pub fn page_count(&self) -> u64 {
        self.document.page_count()
    }

    pub fn page_number(&self) -> u64 {
        self.page.offset() / PAGE_BYTES as u64 + 1
    }

    pub fn go_to(&mut self, number: u64) -> io::Result<()> {
        let index = number.checked_sub(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, strings().page_starts_at_one)
        })?;
        self.page = self.document.read_page(index)?;
        self.first_line = self.lines_before(self.page.offset())? + 1;
        Ok(())
    }
}

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// SFTP downloads are temporary copies deleted at quit, so they are not worth reopening.
pub(super) fn belongs_in_recents(path: &Path) -> bool {
    !path.starts_with(super::sftp::cache_folder())
}

/// Index of the first dropped item that is not a folder; Moru opens one file per window.
pub(super) fn first_openable(is_folder: &[bool]) -> Option<usize> {
    is_folder.iter().position(|folder| !folder)
}

fn is_markdown(url: &NSURL) -> bool {
    let Some(ext) = url.pathExtension() else {
        return false;
    };
    if matches!(ext.to_string().to_lowercase().as_str(), "md" | "markdown") {
        return true;
    }
    let markdown = UTType::typeWithIdentifier(ns_string!("net.daringfireball.markdown"));
    let file_type = UTType::typeWithFilenameExtension(&ext);
    matches!((file_type, markdown), (Some(t), Some(m)) if t.conformsToType(&m))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Native {
    Pdf,
    Image,
}

fn prefers_preview(file_type: &UTType) -> bool {
    // These framework constants are available from the app's minimum target, macOS 11.
    let preview_types = unsafe {
        [
            UTTypeImage,
            UTTypeAudiovisualContent,
            UTTypeCompositeContent,
            UTTypeRTF,
        ]
    };
    preview_types
        .iter()
        .any(|parent| file_type.conformsToType(parent))
}

#[cfg(test)]
mod tests {
    use super::{belongs_in_recents, first_openable, is_markdown, OpenFile};
    use moru_reader::Encoding;
    use objc2_foundation::{NSString, NSURL};
    use std::io::Write;

    fn url(path: &str) -> objc2::rc::Retained<NSURL> {
        NSURL::fileURLWithPath(&NSString::from_str(path))
    }

    #[test]
    fn recognizes_markdown_extensions() {
        assert!(is_markdown(&url("/tmp/README.md")));
        assert!(is_markdown(&url("/tmp/notes.MARKDOWN")));
        assert!(!is_markdown(&url("/tmp/notes.txt")));
        assert!(!is_markdown(&url("/tmp/md")));
    }

    #[test]
    fn first_openable_skips_folders() {
        assert_eq!(first_openable(&[true, false, false]), Some(1));
        assert_eq!(first_openable(&[true]), None);
        assert_eq!(first_openable(&[]), None);
    }

    #[test]
    fn notices_a_file_that_grew() {
        let path = std::env::temp_dir().join(format!("moru-reload-{}.txt", std::process::id()));
        std::fs::write(&path, "one\n").unwrap();
        let file = OpenFile::open(NSURL::from_file_path(&path).unwrap()).unwrap();
        assert!(!file.changed_on_disk());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"two\n")
            .unwrap();
        assert!(file.changed_on_disk());
        std::fs::remove_file(&path).unwrap();
        assert!(
            !file.changed_on_disk(),
            "a vanished file keeps what is on screen"
        );
    }

    #[test]
    fn find_steps_through_matches_and_pages() {
        let path = std::env::temp_dir().join(format!("moru-find-{}.txt", std::process::id()));
        let page = moru_reader::PAGE_BYTES as u64;
        let mut text = "x".repeat(moru_reader::PAGE_BYTES * 3);
        text.replace_range(10..13, "aaa");
        let far = moru_reader::PAGE_BYTES + 5;
        text.replace_range(far..far + 3, "Cat");
        let last = 2 * moru_reader::PAGE_BYTES + 7;
        text.replace_range(last..last + 3, "dog");
        std::fs::write(&path, &text).unwrap();
        let mut file = OpenFile::open(NSURL::from_file_path(&path).unwrap()).unwrap();
        // Overlapping matches each get their own step.
        assert_eq!(file.find("aa", true, false).unwrap(), Some(10));
        assert_eq!(file.find("aa", true, false).unwrap(), Some(11));
        assert_eq!(
            file.find("cat", true, true).unwrap(),
            Some(page + 5),
            "new query, any case"
        );
        assert_eq!(file.page_number(), 2);
        assert_eq!(
            file.find("cat", true, false).unwrap(),
            None,
            "case matters when asked"
        );
        // After the user goes back to page 1, the search starts there, not at the old match.
        file.go_to(1).unwrap();
        assert_eq!(file.find("cat", true, true).unwrap(), Some(page + 5));
        assert_eq!(
            file.find("dog", false, false).unwrap(),
            None,
            "nothing before page 2"
        );
        assert_eq!(file.find("dog", true, false).unwrap(), Some(2 * page + 7));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn downloaded_remote_files_stay_out_of_recents() {
        let cached = super::super::sftp::cache_folder().join("1/notes.txt");
        assert!(!belongs_in_recents(&cached));
        assert!(belongs_in_recents(std::path::Path::new(
            "/Users/me/notes.txt"
        )));
    }

    #[test]
    fn a_chosen_encoding_overrides_detection_until_cleared() {
        let path = std::env::temp_dir().join(format!("moru-enc-{}.txt", std::process::id()));
        std::fs::write(&path, "plain").unwrap();
        let mut file = OpenFile::open(NSURL::from_file_path(&path).unwrap()).unwrap();
        assert_eq!(file.encoding, Some(Encoding::Utf8));
        file.choose_encoding(Some(Encoding::Cp949));
        assert_eq!(
            (file.encoding, file.chosen_encoding()),
            (Some(Encoding::Cp949), Some(Encoding::Cp949))
        );
        file.choose_encoding(None);
        assert_eq!(
            (file.encoding, file.chosen_encoding()),
            (Some(Encoding::Utf8), None)
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn numbers_lines_across_pages_and_goes_to_a_line() {
        let path = std::env::temp_dir().join(format!("moru-lines-{}.txt", std::process::id()));
        std::fs::write(&path, "a\n".repeat(moru_reader::PAGE_BYTES)).unwrap();
        let mut file = OpenFile::open(NSURL::from_file_path(&path).unwrap()).unwrap();
        assert_eq!(file.first_line, 1);
        file.go_to(2).unwrap();
        assert_eq!(file.first_line, moru_reader::PAGE_BYTES as u64 / 2 + 1);
        let half = moru_reader::PAGE_BYTES as u64 / 2;
        assert_eq!(file.go_to_line(half + 3).unwrap(), Some(2 * half + 4));
        assert_eq!(file.page_number(), 2);
        assert_eq!(file.go_to_line(3).unwrap(), Some(4));
        assert_eq!((file.page_number(), file.first_line), (1, 1));
        assert_eq!(file.go_to_line(10 * half).unwrap(), None);
        std::fs::remove_file(&path).unwrap();
    }
}
