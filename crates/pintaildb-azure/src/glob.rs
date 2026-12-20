// Ported from azure-ext/src/azure_blob_filesystem.cpp (`AzureBlobStorageFileSystem::Glob`) and
// azure-ext/src/azure_dfs_filesystem.cpp (`AzureDfsStorageFileSystem::Glob`, `Walk`), at the commit
// cpp-baseline/.github/config/extensions/azure.cmake pins @ rust-port-baseline
//
//! [`Glob`]: the files a glob names, found by listing, for both of Azure's services. `az://` lists every name from the
//! pattern's prefix up to its first wildcard; `abfss://` walks the directories that the pattern's segments match, and
//! lists what is under a final `**` recursively.
//!
//! Not in C++, which lists everything when the glob is opened: it is lazy, a page (or a directory of the walk) each
//! [`GlobFiles::next_files`], in the order Azure lists in. And a caller that wants only some directories (a filter on
//! hive partitions) goes on with a copy of the glob that leaves out the others ([`GlobFiles::pruned`]):
//! - The walk doesn't go into them.
//! - A listing of every name can't start after one of them, as S3's can. When a page ends in one, the directories beside
//!   it and beside those it is in are listed by themselves (`delimiter=/`), and the glob goes on in those that are
//!   wanted, if that seems to take no more requests than the rest of the names ([`Glob::beside`]).

use crate::rest::RequestFailure;
use crate::{Properties, operation_error, remember_listed, segments_match};
use pintaildb_common::file_system::{DirectoryFilter, FileOpener, GlobFiles, MetadataCache, glob_match};
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// What a listing gives: a file, or a directory (its name without a `/` at its end).
#[derive(Debug, Clone, Default)]
pub struct Listed {
    pub name: String,
    pub properties: Properties,
}

impl Listed {
    /// The name as names below it start: with a `/` after a directory's. Names sort by it as Azure lists them.
    fn key(&self) -> String {
        if self.properties.is_directory {
            format!("{}/", self.name)
        } else {
            self.name.clone()
        }
    }
}

/// A page of a listing.
#[derive(Debug, Default)]
pub struct Page {
    pub listed: Vec<Listed>,
    /// where the next page goes on; empty on the last
    pub next: String,
}

/// A container's listings, of one of the services.
pub trait Lister: Send + Sync {
    /// The page from `marker` (empty for the first) of the names that start with `prefix`, which for ADLS Gen2 is a
    /// directory, ending in `/`, or empty: every name, or without `recursive` up to the next `/` after the prefix.
    fn page(&self, prefix: &str, marker: &str, recursive: bool) -> std::result::Result<Page, RequestFailure>;
}

/// The pattern of a glob, without its container.
#[derive(Debug, Clone)]
pub enum Pattern {
    /// `Match`, a segment at a time (`az://`)
    Segments(Vec<String>),
    /// `Glob::Glob` on the whole name (`abfss://`)
    Whole(String),
}

impl Pattern {
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Segments(pattern) => {
                let key: Vec<&str> = name.split('/').collect();
                let pattern: Vec<&str> = pattern.iter().map(String::as_str).collect();
                segments_match(&key, &pattern)
            }
            Self::Whole(pattern) => glob_match(name.as_bytes(), pattern.as_bytes()),
        }
    }

    /// Whether a name below `directory`, which ends in `/`, could match.
    fn matches_below(&self, directory: &str) -> bool {
        fn below(key: &[&str], pattern: &[String]) -> bool {
            match (key.split_first(), pattern.split_first()) {
                (_, None) => false,
                (None, Some(_)) => true,
                (Some((first, key_rest)), Some((pattern_first, pattern_rest))) => {
                    pattern_first == "**"
                        || glob_match(first.as_bytes(), pattern_first.as_bytes()) && below(key_rest, pattern_rest)
                }
            }
        }
        match self {
            Self::Segments(pattern) => {
                let key: Vec<&str> = directory.strip_suffix('/').unwrap_or(directory).split('/').collect();
                below(&key, pattern)
            }
            Self::Whole(_) => true,
        }
    }
}

/// What the last page of a listing of every name showed.
#[derive(Debug, Clone, Default)]
struct Seen {
    /// the last name ([`Listed::key`])
    last: String,
    /// how many directories of each depth below the prefix the page has names of
    directories: Vec<usize>,
    /// how many names the page has of the directory of each depth that its last name is in
    within: Vec<usize>,
    /// how many names the page has
    names: usize,
    /// the names came in an order that tells which directories are done
    in_order: bool,
}

impl Seen {
    fn of(page: &Page, prefix: &str, before: Option<&Self>) -> Self {
        let mut seen = Self {
            last: before.map_or_else(String::new, |before| before.last.clone()),
            directories: Vec::new(),
            within: Vec::new(),
            names: page.listed.len(),
            in_order: before.is_none_or(|before| before.in_order),
        };
        let mut previous: Option<String> = None;
        for listed in &page.listed {
            let key = listed.key();
            seen.in_order &= seen.last.is_empty() || follows(&seen.last, &key);
            let shared = previous.as_ref().map_or(0, |previous| {
                previous.bytes().zip(key.bytes()).take_while(|(a, b)| a == b).count()
            });
            let mut depths = 0;
            for (depth, at) in slashes(&key, prefix).enumerate() {
                if seen.directories.len() <= depth {
                    seen.directories.push(0);
                }
                let new = previous.is_none() || at >= shared;
                seen.directories[depth] += usize::from(new);
                if new {
                    seen.within.truncate(depth);
                    seen.within.push(0);
                }
                seen.within[depth] += 1;
                depths = depth + 1;
            }
            seen.within.truncate(depths);
            seen.last.clone_from(&key);
            previous = Some(key);
        }
        seen
    }
}

/// Where the directories below `prefix` that `key` is in end.
fn slashes<'a>(key: &'a str, prefix: &str) -> impl Iterator<Item = usize> + 'a {
    let start = prefix.len();
    key.match_indices('/').map(|(at, _)| at).filter(move |at| *at >= start)
}

/// How many directories deep `directory`, which ends in `/`, is in the container.
fn level(directory: &str) -> usize {
    directory.matches('/').count()
}

/// Whether `next` can come right after `key` where each directory's names come together, whichever way `/` sorts among
/// the other characters (an account with directories may put `a/x` before `a-b`). A directory must come with its names
/// after it: one without may be an empty one, but also one whose names come later.
fn follows(key: &str, next: &str) -> bool {
    if key.ends_with('/') {
        return next.len() > key.len() && next.starts_with(key);
    }
    match key.bytes().zip(next.bytes()).find(|(a, b)| a != b) {
        Some((a, b)) => a < b || a == b'/' || b == b'/',
        None => key.len() < next.len(),
    }
}

/// Where a file or directory `name` comes beside the directory `child`, whose names were listed up to one of them:
/// before it (`Some(true)`), after it (`Some(false)`), or either, as `/` sorts (`None`).
fn comes_before(name: &str, child: &str) -> Option<bool> {
    if name == child {
        // a file of the directory's name
        return Some(true);
    }
    let shared = name.bytes().zip(child.bytes()).take_while(|(a, b)| a == b).count();
    match (name.as_bytes().get(shared), child.as_bytes().get(shared)) {
        (Some(a), Some(b)) => Some(a < b),
        // the shorter is followed by `/`, or is a file's whole name
        (None, Some(b)) => (*b > b'/').then_some(true),
        (Some(a), None) => (*a > b'/').then_some(false),
        (None, None) => Some(true),
    }
}

/// A listing of every name from `prefix`.
#[derive(Debug, Clone, Default)]
struct Names {
    prefix: String,
    marker: String,
    /// of the last page; `None` before the first
    seen: Option<Seen>,
    /// it goes on page by page, whatever is wanted
    settled: bool,
    /// how many names it gave
    listed: usize,
}

/// What is still to do.
#[derive(Debug, Clone)]
enum Step {
    Names(Names),
    /// `Walk`: the files below `directory` that match, whose first `end_match` bytes of the pattern the directories in it
    /// match
    Walk {
        directory: String,
        end_match: usize,
    },
    /// a file that matches
    File(Listed),
}

/// The files of a glob.
#[derive(Clone)]
pub struct Glob {
    lister: Arc<dyn Lister>,
    /// the file system's name and the pattern, as errors show them
    file_system: &'static str,
    shown: String,
    /// what comes before a found name: [`crate::url::ParsedUrl::container_url`]
    container_url: String,
    pattern: Pattern,
    /// where the files found are remembered, so that opening one asks nothing
    metadata_cache: Option<Arc<MetadataCache>>,
    /// what is left, the next last
    steps: Vec<Step>,
    /// the directories wanted, where not all are
    wanted: Option<DirectoryFilter>,
    /// directories that are not wanted were not listed
    left_out: bool,
    /// how many directories of each level (the `/` in their names) were listed by themselves to the end, and the names
    /// they had
    sizes: BTreeMap<usize, (usize, usize)>,
    /// the levels at which leaving out a directory does not save the requests it takes to find out what is beside it
    not_worth: BTreeSet<usize>,
}

impl Glob {
    fn new(
        lister: Arc<dyn Lister>,
        opener: &dyn FileOpener,
        file_system: &'static str,
        shown: &str,
        container_url: String,
        pattern: Pattern,
        step: Step,
    ) -> Self {
        Self {
            lister,
            file_system,
            shown: shown.to_string(),
            container_url,
            pattern,
            metadata_cache: opener.metadata_cache(),
            steps: vec![step],
            wanted: None,
            left_out: false,
            sizes: BTreeMap::new(),
            not_worth: BTreeSet::new(),
        }
    }

    /// `AzureBlobStorageFileSystem::Glob` of `path`, whose first wildcard is at `first_wildcard`.
    pub fn of_names(
        lister: Arc<dyn Lister>,
        opener: &dyn FileOpener,
        file_system: &'static str,
        shown: &str,
        container_url: String,
        path: &str,
        first_wildcard: usize,
    ) -> Self {
        let pattern = Pattern::Segments(path.split('/').map(str::to_string).collect());
        let names = Step::Names(Names {
            prefix: path[..first_wildcard].to_string(),
            ..Names::default()
        });
        Self::new(lister, opener, file_system, shown, container_url, pattern, names)
    }

    /// `AzureDfsStorageFileSystem::Glob` of `path`, whose first wildcard is at `first_wildcard`.
    pub fn of_directories(
        lister: Arc<dyn Lister>,
        opener: &dyn FileOpener,
        file_system: &'static str,
        container_url: String,
        path: &str,
        first_wildcard: usize,
    ) -> Self {
        let root_end = path[..first_wildcard].rfind('/').unwrap_or(0);
        let walk = Step::Walk {
            directory: path[..root_end].to_string(),
            end_match: path[root_end + 1..]
                .find('/')
                .map_or(path.len(), |at| at + root_end + 1),
        };
        let pattern = Pattern::Whole(path.to_string());
        Self::new(lister, opener, file_system, path, container_url, pattern, walk)
    }

    /// Every file, sorted.
    pub fn expand(mut self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        while let Some(files) = self.next_files()? {
            found.extend(files);
        }
        found.sort();
        Ok(found)
    }

    fn page(&self, prefix: &str, marker: &str, recursive: bool) -> Result<Page> {
        self.lister
            .page(prefix, marker, recursive)
            .map_err(|failure| operation_error(self.file_system, "Read to", &self.shown, failure))
    }

    /// What is directly in `prefix`, every page.
    fn directory(&self, prefix: &str) -> Result<Vec<Listed>> {
        let mut listed = Vec::new();
        let mut marker = String::new();
        loop {
            let page = self.page(prefix, &marker, false)?;
            listed.extend(page.listed);
            if page.next.is_empty() {
                return Ok(listed);
            }
            marker = page.next;
        }
    }

    /// Whether files below `directory`, which ends in `/`, are wanted.
    fn wants(&self, directory: &str) -> bool {
        self.wanted.as_ref().is_none_or(|wanted| {
            self.pattern.matches_below(directory) && wanted(&format!("{}/{directory}", self.container_url))
        })
    }

    /// The URL of a file found, whose properties are remembered.
    fn found(&self, file: &Listed) -> String {
        let path = format!("{}/{}", self.container_url, file.name);
        remember_listed(self.metadata_cache.as_deref(), &path, &file.properties);
        path
    }

    /// The next page of `names`, or what to do in its place.
    fn list_names(&mut self, mut names: Names, found: &mut Vec<String>) -> Result<()> {
        if self.wanted.is_some() && !names.settled {
            match self.beside(&names)? {
                Beside::Wanted => {}
                Beside::Names => names.settled = true,
                Beside::NotWorth(level) => {
                    self.not_worth.insert(level);
                }
                Beside::Steps(steps) => {
                    self.left_out = true;
                    self.steps.extend(steps);
                    return Ok(());
                }
            }
        }
        let page = self.page(&names.prefix, &names.marker, true)?;
        for listed in &page.listed {
            if !listed.properties.is_directory && self.pattern.matches(&listed.name) {
                found.push(self.found(listed));
            }
        }
        names.listed += page.listed.len();
        if page.next.is_empty() {
            if names.prefix.ends_with('/') {
                let size = self.sizes.entry(level(&names.prefix)).or_default();
                *size = (size.0 + 1, size.1 + names.listed);
            }
        } else {
            names.seen = Some(Seen::of(&page, &names.prefix, names.seen.as_ref()));
            names.marker = page.next;
            self.steps.push(Step::Names(names));
        }
        Ok(())
    }

    /// Where the last page of `names` ended in a directory that is not wanted: what comes after it, in place of the
    /// names after that page. The directories beside it and beside each it is in, below the prefix, are listed by
    /// themselves, a request or so each, and those wanted then take a listing each.
    ///
    /// The names go on as they were where that would not save requests, as far as the last page tells: it had names of
    /// `n` directories of that depth, so the `d` directories left take about `d / n` pages, where the wanted ones alone
    /// take one each or more. They also do where the order of the names leaves open which directories are done.
    ///
    /// Once directories of the level that is not wanted were listed to the end, their size tells how many names leaving
    /// it out saves. Where that is fewer than the pages it costs would hold, that level is listed whole from then on.
    fn beside(&self, names: &Names) -> Result<Beside> {
        let Some(seen) = &names.seen else {
            return Ok(Beside::Wanted);
        };
        let mut parent = names.prefix.len();
        // the directories the last name is in, up to the first that is not wanted: where each is, and where it ends
        let mut path = Vec::new();
        let mut depth = None;
        for (at, end) in slashes(&seen.last, &names.prefix).enumerate() {
            path.push((parent, end));
            if !self.wants(&seen.last[..=end]) {
                depth = Some(at);
                break;
            }
            parent = end + 1;
        }
        let Some(depth) = depth else {
            return Ok(Beside::Wanted);
        };
        if !seen.in_order {
            return Ok(Beside::Names);
        }
        let left_out = path.last().map_or("", |(_, end)| &seen.last[..=*end]);
        let left_out_level = level(left_out);
        if self.not_worth.contains(&left_out_level) {
            return Ok(Beside::Wanted);
        }
        let (mut requests, mut unwanted, mut unwanted_above) = (0, 0, false);
        let of_a_page = seen.directories.get(depth).copied().unwrap_or(1).max(1);
        // the last name's own directory has names left too
        let (mut directories, mut wanted) = (1, 0);
        let mut steps = Vec::new();
        for (at, (parent, end)) in path.into_iter().enumerate() {
            let child = &seen.last[..end];
            let mut after = Vec::new();
            let mut marker = String::new();
            loop {
                let page = self.page(&seen.last[..parent], &marker, false)?;
                requests += 1;
                for listed in page.listed {
                    match comes_before(&listed.name, child) {
                        // the directory itself too
                        Some(true) => continue,
                        Some(false) => {}
                        None => return Ok(Beside::Names),
                    }
                    if listed.properties.is_directory {
                        directories += 1;
                        if !self.wants(&listed.key()) {
                            if at == depth {
                                unwanted += 1;
                            } else {
                                unwanted_above = true;
                            }
                            continue;
                        }
                        wanted += 1;
                    } else if !self.pattern.matches(&listed.name) {
                        continue;
                    }
                    after.push(listed);
                }
                // not only after the last page: there may be many to list for nothing
                if wanted * of_a_page > directories {
                    return Ok(Beside::Names);
                }
                if page.next.is_empty() {
                    break;
                }
                marker = page.next;
            }
            after.sort_by_key(|listed| std::cmp::Reverse(listed.key()));
            steps.extend(after.into_iter().map(|listed| {
                if listed.properties.is_directory {
                    Step::Names(Names {
                        prefix: listed.key(),
                        ..Names::default()
                    })
                } else {
                    Step::File(listed)
                }
            }));
        }
        if let Some((count, names)) = self.sizes.get(&left_out_level)
            && !unwanted_above
        {
            let size = names / count;
            let saved = size.saturating_sub(seen.within.get(depth).copied().unwrap_or(0)) + unwanted * size;
            // each wanted one listed by itself ends in a page that is half full, say
            if 2 * saved <= (2 * requests + wanted) * seen.names {
                return Ok(Beside::NotWorth(left_out_level));
            }
        }
        Ok(Beside::Steps(steps))
    }

    /// `Walk` of one directory: the files in it that match, and the directories to go on in.
    fn walk(&mut self, directory: &str, end_match: usize) -> Result<()> {
        let Pattern::Whole(pattern) = &self.pattern else {
            unreachable!("only a pattern of whole names is walked");
        };
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let double_star = pattern
            .get(..(end_match + 2).min(pattern.len()))
            .and_then(|head| head.rfind("**"));
        if double_star.is_some() {
            if pattern.len() > end_match {
                return Err(Error::new(
                    ErrorKind::NotImplemented,
                    format!(
                        "abfss do not manage recursive lookup patterns, {pattern} is therefor illegal, only pattern \
                         ending by ** are allowed."
                    ),
                ));
            }
            self.steps.push(Step::Names(Names {
                prefix,
                ..Names::default()
            }));
            return Ok(());
        }
        let mut listed = self.directory(&prefix)?;
        listed.sort_by_key(|listed| std::cmp::Reverse(listed.key()));
        let mut steps = Vec::new();
        let mut left_out = false;
        for path in listed {
            if !path.properties.is_directory {
                if self.pattern.matches(&path.name) {
                    steps.push(Step::File(path));
                }
            } else if end_match < pattern.len() && glob_match(path.name.as_bytes(), &pattern.as_bytes()[..end_match]) {
                if !self.wants(&path.key()) {
                    left_out = true;
                    continue;
                }
                let end_match = pattern[end_match + 1..]
                    .find('/')
                    .map_or(pattern.len(), |at| at + end_match + 1);
                steps.push(Step::Walk {
                    directory: path.name,
                    end_match,
                });
            }
        }
        self.steps.extend(steps);
        self.left_out |= left_out;
        Ok(())
    }
}

/// What [`Glob::beside`] found.
enum Beside {
    /// the last page ended in a directory that is wanted, or there was none
    Wanted,
    /// the rest is to be listed page by page
    Names,
    /// the next page is to be listed, and leaving out directories of this level is not to be tried again
    NotWorth(usize),
    /// the steps in place of the rest, the next last
    Steps(Vec<Step>),
}

impl GlobFiles for Glob {
    /// One page more, or one directory of the walk (none of its files, where it has directories to list before them).
    fn next_files(&mut self) -> Result<Option<Vec<String>>> {
        let mut found = Vec::new();
        match self.steps.pop() {
            None => return Ok(None),
            Some(Step::Names(names)) => self.list_names(names, &mut found)?,
            Some(Step::Walk { directory, end_match }) => self.walk(&directory, end_match)?,
            Some(file) => self.steps.push(file),
        }
        while let Some(Step::File(file)) = self.steps.last() {
            found.push(self.found(file));
            self.steps.pop();
        }
        Ok(Some(found))
    }

    fn pruned(&self, wanted: &DirectoryFilter) -> Option<Box<dyn GlobFiles>> {
        let mut glob = self.clone();
        glob.wanted = Some(wanted.clone());
        let steps = std::mem::take(&mut glob.steps);
        let count = steps.len();
        glob.steps = steps
            .into_iter()
            .filter(|step| match step {
                // a listing that has begun goes on from its last page
                Step::Names(names) => names.seen.is_some() || !names.prefix.ends_with('/') || glob.wants(&names.prefix),
                Step::Walk { directory, .. } => directory.is_empty() || glob.wants(&format!("{directory}/")),
                Step::File(_) => true,
            })
            .collect();
        glob.left_out |= glob.steps.len() < count;
        Some(Box::new(glob))
    }

    fn left_out(&self) -> bool {
        self.left_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Names in pages of `size`, with `/` before every other character where `directories_first`.
    struct Names {
        names: Vec<String>,
        size: usize,
        directories_first: bool,
        requests: AtomicUsize,
    }

    impl Lister for Names {
        fn page(&self, prefix: &str, marker: &str, recursive: bool) -> std::result::Result<Page, RequestFailure> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            let order = |name: &str| {
                if self.directories_first {
                    name.replace('/', "\u{1}")
                } else {
                    name.to_string()
                }
            };
            let keys: BTreeSet<(String, String)> = self
                .names
                .iter()
                .filter_map(|name| {
                    let rest = name.strip_prefix(prefix)?;
                    let end = rest.find('/').filter(|_| !recursive);
                    let key = end.map_or(name.as_str(), |end| &name[..=prefix.len() + end]);
                    Some((order(key), key.to_string()))
                })
                .collect();
            let start: usize = marker.parse().unwrap_or(0);
            let listed = keys
                .iter()
                .skip(start)
                .take(self.size)
                .map(|(_, key)| Listed {
                    name: key.strip_suffix('/').unwrap_or(key).to_string(),
                    properties: Properties {
                        is_directory: key.ends_with('/'),
                        ..Properties::default()
                    },
                })
                .collect();
            let end = start + self.size;
            Ok(Page {
                listed,
                next: if end < keys.len() {
                    end.to_string()
                } else {
                    String::new()
                },
            })
        }
    }

    /// The files of `pattern` in directories that `wanted` holds for, pruned after `pages` pages, whether every file is
    /// given once, and the requests it took.
    fn run(
        names: &[String],
        (size, directories_first): (usize, bool),
        pattern: &str,
        pages: usize,
        wanted: fn(&str) -> bool,
    ) -> (Vec<String>, usize) {
        let lister = Arc::new(Names {
            names: names.to_vec(),
            size,
            directories_first,
            requests: AtomicUsize::new(0),
        });
        let mut glob = Glob {
            lister: lister.clone(),
            file_system: "",
            shown: String::new(),
            container_url: "az://c".into(),
            pattern: Pattern::Segments(pattern.split('/').map(str::to_string).collect()),
            metadata_cache: None,
            steps: vec![Step::Names(super::Names {
                prefix: pattern[..pattern.find('*').unwrap()].to_string(),
                ..super::Names::default()
            })],
            wanted: None,
            left_out: false,
            sizes: BTreeMap::new(),
            not_worth: BTreeSet::new(),
        };
        let mut found = Vec::new();
        for _ in 0..pages {
            found.extend(glob.next_files().unwrap().unwrap_or_default());
        }
        let filter: DirectoryFilter = Arc::new(wanted);
        let mut pruned = glob.pruned(&filter).unwrap();
        while let Some(files) = pruned.next_files().unwrap() {
            found.extend(files);
        }
        let count = found.len();
        let files: Vec<String> = found
            .into_iter()
            .map(|file| file["az://c/".len()..].to_string())
            .filter(|file| {
                file.match_indices('/')
                    .all(|(at, _)| wanted(&format!("az://c/{}", &file[..=at])))
            })
            .collect();
        let distinct: BTreeSet<&String> = files.iter().collect();
        assert_eq!(distinct.len(), files.len(), "a file twice, of {count}");
        (files, lister.requests.load(Ordering::Relaxed))
    }

    #[test]
    fn a_pruned_glob_gives_every_wanted_file_once() {
        // directories whose names sort differently with a `/` after them, files beside them, and nested ones
        let mut names = Vec::new();
        for directory in ["y=1", "y=1-b", "y=10", "y=2", "y=2.5", "y=3"] {
            for month in ["m=1", "m=1 x", "m=2"] {
                for file in 0..4 {
                    names.push(format!("d/{directory}/{month}/f{file}.csv"));
                }
            }
            names.push(format!("d/{directory}/top.csv"));
            names.push(format!("d/{directory}.csv"));
        }
        names.push("d/z.csv".into());
        names.push("e/y=1/m=1/f.csv".into());
        let filters: [fn(&str) -> bool; 5] = [
            |directory| !directory.contains("/y=") || directory.contains("/y=2/"),
            |directory| !directory.contains("/m=") || directory.contains("/m=2/"),
            |directory| !directory.contains("/y=1/"),
            |_| true,
            |directory| !directory.contains("/y="),
        ];
        for pattern in ["d/*/*/*.csv", "d/**", "d/y=*/*/*.csv"] {
            let segments: Vec<&str> = pattern.split('/').collect();
            for (at, wanted) in filters.iter().enumerate() {
                let mut expected: Vec<String> = names
                    .iter()
                    .filter(|name| segments_match(&name.split('/').collect::<Vec<_>>(), &segments))
                    .filter(|name| {
                        name.match_indices('/')
                            .all(|(end, _)| wanted(&format!("az://c/{}", &name[..=end])))
                    })
                    .cloned()
                    .collect();
                expected.sort();
                for directories_first in [false, true] {
                    for size in [1, 2, 3, 5, 7, 12, 1000] {
                        for pages in 0..4 {
                            let (mut files, _) = run(&names, (size, directories_first), pattern, pages, *wanted);
                            let shown = format!("{pattern}, filter {at}, {size} a page, {directories_first}, {pages}");
                            if !directories_first {
                                assert!(files.is_sorted(), "{shown}: {files:?}");
                            }
                            files.sort();
                            assert_eq!(files, expected, "{shown}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn directories_are_left_out_where_it_saves_requests() {
        // 20 directories of 50 files, 10 a page
        let dense: Vec<String> = (0..1000).map(|file| format!("y={:02}/f{file:04}", file / 50)).collect();
        let one: fn(&str) -> bool = |directory| directory.ends_with("/y=13/");
        let (files, requests) = run(&dense, (10, false), "*/*", 1, one);
        assert_eq!(files.len(), 50);
        // the first page, two of the directories, five of the one wanted
        assert_eq!(requests, 8);
        // one file in each: the rest of the names takes fewer pages than a request for each directory wanted
        let sparse: Vec<String> = (0..1000).map(|file| format!("y={file:03}/f")).collect();
        let odd: fn(&str) -> bool = |directory| {
            directory
                .strip_suffix('/')
                .is_some_and(|name| name.ends_with(['1', '3', '5', '7', '8']))
        };
        let (files, requests) = run(&sparse, (100, false), "*/*", 1, odd);
        assert_eq!(files.len(), 500);
        // ten pages, and two to find out
        assert_eq!(requests, 12);
        // 10 directories of `months` of 15 files each, of which one month is wanted
        let months = |months: usize| -> Vec<String> {
            (0..10 * months * 15)
                .map(|file| format!("y={}/m={:02}/f{file:04}", file / (months * 15), file / 15 % months))
                .collect()
        };
        let second: fn(&str) -> bool = |directory| !directory.contains("/m=") || directory.ends_with("/m=01/");
        // half a page to leave out in each directory, which a request to find out does not save: the first two tell
        let (files, requests) = run(&months(2), (10, false), "*/*/*", 1, second);
        assert_eq!(files.len(), 150);
        assert_eq!(requests, 33);
        // where there are ten more months to leave out, it does: of 180 pages, one, two to find out and two of the month
        // wanted in each directory, and the one that lists the directories
        let (files, requests) = run(&months(12), (10, false), "*/*/*", 1, second);
        assert_eq!(files.len(), 150);
        assert_eq!(requests, 51);
    }

    #[test]
    fn the_order_of_names_tells_what_is_done() {
        assert!(follows("a/x", "a/y") && follows("a/x", "b") && follows("a", "a/x"));
        assert!(follows("a/x", "a-b") && follows("a-b", "a/x"));
        assert!(!follows("b/x", "a/x") && !follows("a/x", "a/x"));
        // a directory without its names after it
        assert!(follows("a/", "a/x") && !follows("a/", "b/"));
        assert_eq!(comes_before("y=1", "y=2"), Some(true));
        assert_eq!(comes_before("y=10", "y=1"), Some(false));
        assert_eq!(comes_before("y=1", "y=10"), Some(true));
        assert_eq!(comes_before("y=1-b", "y=1"), None);
        assert_eq!(comes_before("y=1", "y=1-b"), None);
    }
}
