//! Running a query against the index.
//!
//! Pass 1 evaluates the query on index metadata in parallel, walking entries
//! in their (name-sorted) order so results come out sorted. Terms that need
//! file contents evaluate to "maybe" here (three-valued logic), so pass 2 only
//! reads the files that could still match.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rayon::prelude::*;

use super::index::{FLAG_SYMLINK, Index};
use super::{doc_text, spotlight};
use super::query::{Node, Pred, Query};

#[derive(Clone, Debug)]
pub struct SearchOptions {
    /// Only entries inside this folder (an index entry id).
    pub under: Option<u32>,
    /// Include hidden files and anything inside hidden folders.
    pub include_hidden: bool,
    /// `content:` skips files larger than this.
    pub max_content_bytes: u64,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self { under: None, include_hidden: false, max_content_bytes: 20 * 1024 * 1024 }
    }
}

#[derive(Debug, Default)]
pub struct SearchResult {
    /// Matching entry ids, sorted by name.
    pub ids: Vec<u32>,
    /// Cloud files not searched because they aren't downloaded.
    pub not_downloaded: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tri {
    No,
    Maybe,
    Yes,
}

impl Tri {
    fn not(self) -> Tri {
        match self {
            Tri::No => Tri::Yes,
            Tri::Maybe => Tri::Maybe,
            Tri::Yes => Tri::No,
        }
    }
}

impl From<bool> for Tri {
    fn from(b: bool) -> Tri {
        if b { Tri::Yes } else { Tri::No }
    }
}

/// Per-thread scratch space for building paths on demand.
#[derive(Default)]
pub(crate) struct Scratch {
    chain: Vec<u32>,
    path: String,
    lower: String,
    /// `path` and `lower` hold the current subject's path.
    built: bool,
}

/// What a query is tested against: an index entry, or an item found on
/// disk by a live search.
pub(crate) trait Subject {
    fn name(&self) -> &str;
    fn lower_name(&self) -> &str;
    /// Appends the full path to `out` (`chain` is reusable scratch).
    fn write_path(&self, chain: &mut Vec<u32>, out: &mut String);
    /// A real folder (not a package or symlink).
    fn is_dir(&self) -> bool;
    fn size(&self) -> u64;
    /// Modification time in Unix seconds.
    fn mtime(&self) -> i64;
    /// A source entry's attribute; local files have none, so `key:value` never matches them.
    fn attribute(&self, _key: &str) -> Option<&str> {
        None
    }
}

/// An entry of the index.
struct Indexed<'a> {
    index: &'a Index,
    id: u32,
}

impl Subject for Indexed<'_> {
    fn name(&self) -> &str {
        self.index.name(self.id)
    }
    fn lower_name(&self) -> &str {
        self.index.lower_name(self.id)
    }
    fn write_path(&self, chain: &mut Vec<u32>, out: &mut String) {
        self.index.write_path(self.id, chain, out);
    }
    fn is_dir(&self) -> bool {
        self.index.is_dir(self.id)
    }
    fn size(&self) -> u64 {
        self.index.size(self.id)
    }
    fn mtime(&self) -> i64 {
        self.index.mtime(self.id)
    }
}

pub(crate) struct Ctx<'a, S: Subject> {
    pub(crate) subject: &'a S,
    /// File contents for pass 2; `None` in pass 1.
    pub(crate) content: Option<&'a [u8]>,
}

impl<S: Subject> Ctx<'_, S> {
    /// Tests the query against the subject (resets `scratch` for it).
    pub(crate) fn test(&self, node: &Node, scratch: &mut Scratch) -> Tri {
        scratch.built = false;
        self.eval(node, scratch)
    }

    fn eval(&self, node: &Node, scratch: &mut Scratch) -> Tri {
        match node {
            Node::All => Tri::Yes,
            Node::Not(inner) => self.eval(inner, scratch).not(),
            Node::And(parts) => {
                let mut acc = Tri::Yes;
                for p in parts {
                    match self.eval(p, scratch) {
                        Tri::No => return Tri::No,
                        Tri::Maybe => acc = Tri::Maybe,
                        Tri::Yes => {}
                    }
                }
                acc
            }
            Node::Or(parts) => {
                let mut acc = Tri::No;
                for p in parts {
                    match self.eval(p, scratch) {
                        Tri::Yes => return Tri::Yes,
                        Tri::Maybe => acc = Tri::Maybe,
                        Tri::No => {}
                    }
                }
                acc
            }
            Node::Leaf(pred) => self.pred(pred, scratch),
        }
    }

    fn pred(&self, pred: &Pred, scratch: &mut Scratch) -> Tri {
        let subject = self.subject;
        match pred {
            Pred::Name(text) => text.matches(subject.name(), subject.lower_name()).into(),
            Pred::Path(text) => {
                if !scratch.built {
                    scratch.path.clear();
                    subject.write_path(&mut scratch.chain, &mut scratch.path);
                    scratch.lower.clear();
                    scratch.lower.push_str(&scratch.path.to_lowercase());
                    scratch.built = true;
                }
                text.matches(&scratch.path, &scratch.lower).into()
            }
            Pred::Ext(exts) => {
                let name = subject.lower_name();
                (!subject.is_dir()
                    && name.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && exts.iter().any(|e| e == ext)))
                .into()
            }
            Pred::IsDir(dir) => (subject.is_dir() == *dir).into(),
            Pred::Size(range) => (!subject.is_dir() && range.contains(subject.size() as i64)).into(),
            Pred::Modified(range) => range.contains(subject.mtime()).into(),
            Pred::Hidden => Tri::Yes,
            Pred::Attr { key, value } => subject.attribute(key).is_some_and(|v| v.to_lowercase() == *value).into(),
            Pred::Content { re, .. } => {
                if subject.is_dir() {
                    return Tri::No;
                }
                match self.content {
                    Some(bytes) => re.is_match(bytes).into(),
                    None => Tri::Maybe,
                }
            }
        }
    }
}

/// Runs `query`. `scanned` counts files read for `content:`; returns `None`
/// if `cancel` was set.
pub fn search(
    index: &Index,
    query: &Query,
    opts: &SearchOptions,
    scanned: &AtomicUsize,
    cancel: &AtomicBool,
) -> Option<SearchResult> {
    let progress = ContentProgress::default();
    let result = run(index, query, opts, &progress, cancel, None);
    scanned.fetch_add(progress.read.load(Ordering::Relaxed), Ordering::Relaxed);
    result
}

/// Progress of a content search, shared with the UI.
#[derive(Default)]
pub struct ContentProgress {
    /// Text files read so far.
    pub read: AtomicUsize,
    /// Files checked so far (read, or skipped as binary or unreadable).
    pub checked: AtomicUsize,
    /// Files the first phase checks; set when it starts.
    pub first_phase: AtomicUsize,
    /// Files the second phase checks (those Spotlight didn't point to); set
    /// when it starts.
    pub second_phase: AtomicUsize,
    /// Matches so far, unsorted.
    pub found: Mutex<Vec<u32>>,
    /// While set, no more files are read (those being read finish); clearing
    /// it resumes the search.
    pub paused: AtomicBool,
    /// Cloud files skipped because they aren't downloaded.
    pub not_downloaded: AtomicUsize,
}

/// Like `search`, but content queries are read in two phases: first the
/// files Spotlight says contain the words (and those it can't vouch for),
/// then all the others. Matches go to `progress.found` as they're found.
pub fn search_staged(
    index: &Index,
    query: &Query,
    opts: &SearchOptions,
    progress: &ContentProgress,
    cancel: &AtomicBool,
) -> Option<SearchResult> {
    let hits = query.has_content.then(|| spotlight::files_containing(&spotlight_scope(index, opts), &query.content_words)).flatten();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    run(index, query, opts, progress, cancel, hits.as_ref().map(|h| (h, now)))
}

fn run(
    index: &Index,
    query: &Query,
    opts: &SearchOptions,
    progress: &ContentProgress,
    cancel: &AtomicBool,
    // Spotlight's answer for the query's words, and the time now.
    spotlight: Option<(&HashSet<PathBuf>, i64)>,
) -> Option<SearchResult> {
    let include_hidden = opts.include_hidden || query.wants_hidden;
    let check = |scratch: &mut Scratch, id: u32| {
        if cancel.load(Ordering::Relaxed) || index.is_removed(id) || (!include_hidden && index.in_hidden_tree(id)) {
            return None;
        }
        let ctx = Ctx { subject: &Indexed { index, id }, content: None };
        let verdict = ctx.test(&query.root, scratch);
        // Scope check last: it walks parents, the query is usually cheaper.
        (verdict != Tri::No && opts.under.is_none_or(|dir| id != dir && index.is_under(id, dir))).then_some((id, verdict))
    };
    let mut pass1: Vec<(u32, Tri)> =
        index.scanned_ids().into_par_iter().with_min_len(4096).map_init(Scratch::default, check).flatten().collect();
    // Entries added since the full scan aren't in name order: sort and merge them in.
    let mut added: Vec<(u32, Tri)> = index.added_ids().into_par_iter().map_init(Scratch::default, check).flatten().collect();
    if !added.is_empty() {
        added.sort_by(|a, b| index.cmp_ids(a.0, b.0));
        pass1 = index.merge_sorted(pass1, added, |&(id, _)| id);
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if !query.has_content {
        return Some(SearchResult { ids: pass1.into_iter().map(|(id, _)| id).collect(), ..Default::default() });
    }

    // Pass 2: read only the files whose match depends on their contents,
    // those Spotlight points to first.
    let mut matched: Vec<bool> = pass1.iter().map(|&(_, verdict)| verdict == Tri::Yes).collect();
    progress.found.lock().unwrap().extend(pass1.iter().filter(|(_, v)| *v == Tri::Yes).map(|&(id, _)| id));
    let maybe: Vec<usize> = (0..pass1.len()).filter(|&i| pass1[i].1 == Tri::Maybe).collect();
    let (first, second): (Vec<usize>, Vec<usize>) = match spotlight {
        Some((hits, now)) => maybe.into_par_iter().partition(|&i| read_first(index, pass1[i].0, hits, now)),
        None => (maybe, Vec::new()),
    };
    let read_batch = |positions: &[usize]| -> Vec<usize> {
        positions
            .par_iter()
            .map_init(Scratch::default, |scratch, &i| {
                let id = pass1[i].0;
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                progress.checked.fetch_add(1, Ordering::Relaxed);
                if index.size(id) > opts.max_content_bytes {
                    return None;
                }
                let bytes = match read_contents(&index.path(id), opts.max_content_bytes) {
                    Contents::Text(bytes) => bytes,
                    Contents::NotDownloaded => {
                        progress.not_downloaded.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                    Contents::Nothing => return None,
                };
                progress.read.fetch_add(1, Ordering::Relaxed);
                let ctx = Ctx { subject: &Indexed { index, id }, content: Some(&bytes) };
                let hit = ctx.test(&query.root, scratch) == Tri::Yes;
                if hit {
                    progress.found.lock().unwrap().push(id);
                }
                hit.then_some(i)
            })
            .flatten()
            .collect()
    };
    // Read in batches, so a pause takes effect quickly; only this thread
    // waits while paused (the pool's threads stay free for other searches).
    let read = |positions: &[usize]| -> Vec<usize> {
        let mut hits = Vec::new();
        for batch in positions.chunks(512) {
            while progress.paused.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            hits.extend(read_batch(batch));
        }
        hits
    };
    progress.first_phase.store(first.len(), Ordering::Relaxed);
    for i in read(&first) {
        matched[i] = true;
    }
    progress.second_phase.store(second.len(), Ordering::Relaxed);
    for i in read(&second) {
        matched[i] = true;
    }
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let ids = pass1.iter().zip(&matched).filter(|(_, m)| **m).map(|(&(id, _), _)| id).collect();
    Some(SearchResult { ids, not_downloaded: progress.not_downloaded.load(Ordering::Relaxed) })
}

/// The folders a search covers, for Spotlight.
fn spotlight_scope(index: &Index, opts: &SearchOptions) -> Vec<PathBuf> {
    match opts.under {
        Some(dir) => vec![index.path(dir)],
        // Root entries are named by their full path.
        None => (0..index.len() as u32)
            .filter(|&id| index.parent(id).is_none() && !index.is_removed(id))
            .map(|id| PathBuf::from(index.name(id)))
            .collect(),
    }
}

/// Whether to read the file in the first phase: Spotlight says it contains
/// a word, or Spotlight can't be trusted about it.
fn read_first(index: &Index, id: u32, hits: &HashSet<PathBuf>, now: i64) -> bool {
    let path = index.path(id);
    // Spotlight indexes a symlinked file under its target's path.
    if index.flags(id) & FLAG_SYMLINK != 0 {
        let Some(real) = fs::read_link(&path).ok().map(|t| spotlight::normalize(&path.parent().unwrap_or(&path).join(t))) else {
            return true;
        };
        let Ok(meta) = fs::metadata(&real) else { return true };
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
        return hits.contains(&real) || spotlight_unsure(meta.len(), mtime, now);
    }
    hits.contains(&path) || spotlight_unsure(index.size(id), index.mtime(id), now) || is_document(index.lower_name(id))
}

/// Spotlight keeps only part of a big file's words, and takes a while to
/// catch up with changes.
fn spotlight_unsure(size: u64, mtime: i64, now: i64) -> bool {
    size > 100 * 1024 || now - mtime < 3600
}

/// What `content:` searches in a file.
pub(crate) enum Contents {
    Text(Vec<u8>),
    /// A cloud file that isn't on this Mac: reading it would download it.
    NotDownloaded,
    /// Binary, or unreadable.
    Nothing,
}

/// A file's text: a document's extracted text, or a text file's bytes (at
/// most `max` of them; binary files, with a NUL in the first 8 KB, have none).
pub(crate) fn read_contents(path: &Path, max: u64) -> Contents {
    if not_downloaded(path) {
        return Contents::NotDownloaded;
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let doc = ext.as_deref().and_then(doc_text::kind);
    if doc == Some(doc_text::Kind::Pdf) {
        return doc_text::text(path, doc_text::Kind::Pdf, &[]).map_or(Contents::Nothing, Contents::Text);
    }
    let mut bytes = Vec::new();
    if fs::File::open(path).and_then(|f| f.take(max).read_to_end(&mut bytes)).is_err() {
        return Contents::Nothing;
    }
    // Zipped documents; anything else with their extensions (a `.key` that's a key file) is read as text.
    if let Some(kind) = doc
        && bytes.starts_with(b"PK\x03\x04")
    {
        return doc_text::text(path, kind, &bytes).map_or(Contents::Nothing, Contents::Text);
    }
    if bytes[..bytes.len().min(8192)].contains(&0) { Contents::Nothing } else { Contents::Text(bytes) }
}

/// A document whose text `content:` extracts (they're read in the first phase).
fn is_document(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| doc_text::kind(ext).is_some())
}

/// A cloud file (iCloud Drive, OneDrive, …) whose contents aren't on this Mac.
#[cfg(target_os = "macos")]
fn not_downloaded(path: &Path) -> bool {
    use std::os::macos::fs::MetadataExt;
    const SF_DATALESS: u32 = 0x4000_0000;
    fs::metadata(path).is_ok_and(|m| m.st_flags() & SF_DATALESS != 0)
}

#[cfg(not(target_os = "macos"))]
fn not_downloaded(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::index::tests::{sample_index, sample_tree};
    use crate::search::parse;

    fn names(index: &Index, q: &str, opts: &SearchOptions) -> Vec<String> {
        let query = parse(q).unwrap_or_else(|e| panic!("{q}: {e}"));
        let result = search(index, &query, opts, &AtomicUsize::new(0), &AtomicBool::new(false)).unwrap();
        result.ids.iter().map(|&id| index.name(id).to_string()).collect()
    }

    #[test]
    fn query_language() {
        let tmp = sample_tree();
        let index = sample_index(tmp.path());
        let o = SearchOptions::default();
        assert_eq!(names(&index, "img", &o), ["IMG_0001.jpg", "img_0002.PNG"], "case-insensitive, sorted");
        assert_eq!(names(&index, "IMG", &o), ["IMG_0001.jpg"], "smart case");
        assert_eq!(names(&index, "*.jpg", &o), ["IMG_0001.jpg"]);
        assert_eq!(names(&index, "ext:png;jpg", &o), ["IMG_0001.jpg", "img_0002.PNG"]);
        assert_eq!(names(&index, "size:>1mb", &o), ["IMG_0001.jpg"]);
        assert_eq!(names(&index, "folder:find", &o), ["findest"]);
        assert_eq!(names(&index, "file:find", &o), Vec::<String>::new());
        assert_eq!(names(&index, "findest/src", &o), ["main.rs", "src"], "path terms");
        assert_eq!(names(&index, "regex:^img_\\d+\\.", &o), ["IMG_0001.jpg", "img_0002.PNG"]);
        assert_eq!(names(&index, "ext:jpg | ext:md", &o), ["IMG_0001.jpg", "README.md"]);
        assert_eq!(names(&index, "ext:png;jpg !IMG", &o), ["img_0002.PNG"]);
        assert_eq!(names(&index, "dm:today ext:txt", &o), ["notes.txt"]);
        assert!(names(&index, "settings", &o).is_empty(), "hidden folders are skipped");
        assert_eq!(names(&index, "hidden: settings", &o), ["settings.toml"]);
        assert_eq!(names(&index, "Tool", &o), ["Tool.app"]);
    }

    #[test]
    fn content_search() {
        let tmp = sample_tree();
        let index = sample_index(tmp.path());
        let o = SearchOptions::default();
        assert_eq!(names(&index, "content:todo", &o), ["main.rs", "notes.txt"]);
        assert_eq!(names(&index, "content:TODO ext:txt", &o), ["notes.txt"]);
        assert_eq!(names(&index, "content:todo | readme", &o), ["main.rs", "notes.txt", "README.md"]);
        assert_eq!(names(&index, "!content:todo ext:rs;txt;md", &o), ["README.md"]);
        assert!(names(&index, "content:nothing-like-this", &o).is_empty());
    }

    #[test]
    fn two_phase_content_search() {
        let tmp = sample_tree();
        let index = sample_index(tmp.path());
        let o = SearchOptions::default();
        let id = |p: &str| index.find(&tmp.path().join(p)).unwrap();
        // Spotlight knows notes.txt has the word; an hour later nothing counts as just changed.
        let hits = HashSet::from([tmp.path().join("Photos/notes.txt")]);
        let later = index.mtime(id("Photos/notes.txt")) + 7200;
        for q in ["content:todo", "content:TODO ext:txt", "content:todo | readme", "!content:todo ext:rs;txt;md"] {
            let query = parse(q).unwrap();
            let progress = ContentProgress::default();
            let staged = run(&index, &query, &o, &progress, &AtomicBool::new(false), Some((&hits, later))).unwrap();
            let normal = search(&index, &query, &o, &AtomicUsize::new(0), &AtomicBool::new(false)).unwrap();
            assert_eq!(staged.ids, normal.ids, "{q}: same results, same order");
        }
        // Spotlight's file is read (and found) first; main.rs only in the second phase.
        let query = parse("content:todo").unwrap();
        let progress = ContentProgress::default();
        run(&index, &query, &o, &progress, &AtomicBool::new(false), Some((&hits, later))).unwrap();
        assert_eq!(*progress.found.lock().unwrap(), [id("Photos/notes.txt"), id("Projects/findest/src/main.rs")]);
        assert!(progress.second_phase.load(Ordering::Relaxed) > 0);

        // Paused: nothing is read until it resumes.
        let progress = ContentProgress::default();
        progress.paused.store(true, Ordering::Relaxed);
        std::thread::scope(|s| {
            let search = s.spawn(|| run(&index, &query, &o, &progress, &AtomicBool::new(false), Some((&hits, later))));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert_eq!(progress.checked.load(Ordering::Relaxed), 0, "nothing read while paused");
            progress.paused.store(false, Ordering::Relaxed);
            assert_eq!(search.join().unwrap().unwrap().ids.len(), 2, "resumed and finished");
        });
    }

    #[test]
    fn scoped_and_cancelled() {
        let tmp = sample_tree();
        let index = sample_index(tmp.path());
        let photos = index.find(&tmp.path().join("Photos")).unwrap();
        let o = SearchOptions { under: Some(photos), ..Default::default() };
        assert_eq!(names(&index, "", &o), ["2024", "IMG_0001.jpg", "img_0002.PNG", "notes.txt"]);
        let query = parse("img").unwrap();
        assert!(search(&index, &query, &SearchOptions::default(), &AtomicUsize::new(0), &AtomicBool::new(true)).is_none());
    }
}
