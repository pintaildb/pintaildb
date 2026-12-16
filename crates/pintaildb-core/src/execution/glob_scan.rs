// Ported from cpp-baseline/src/function/table/glob.cpp (`GlobFunction`) and `LazyMultiFileList` of
// cpp-baseline/src/common/multi_file/multi_file_list.cpp @ rust-port-baseline
//
//! `glob(...)` in a FROM clause: the files of its patterns, found while the scan runs. A remote file system that lists
//! a page at a time (S3) is asked for the next page only when the scan has given every file found so far, so a query
//! that stops early (`LIMIT`) lists no more of a large bucket than it needs.

use crate::execution::file_system;
use crate::function::udf::{TableUdfRun, TableUdfScan};
use pintaildb_common::Result;
use pintaildb_common::STANDARD_VECTOR_SIZE;
use pintaildb_common::file_system::GlobFiles;
use pintaildb_common::vector::DataChunk;
use std::collections::VecDeque;
use std::sync::Arc;

/// The scan of a `glob(...)` call: its patterns, each with whether it is a file taken as it is (a STRUCT).
pub fn scan(patterns: Vec<(String, bool)>) -> Arc<dyn TableUdfScan> {
    Arc::new(GlobScan { patterns })
}

struct GlobScan {
    patterns: Vec<(String, bool)>,
}

impl TableUdfScan for GlobScan {
    fn init(&self, _column_ids: &[usize]) -> Result<Box<dyn TableUdfRun>> {
        Ok(Box::new(GlobRun {
            patterns: self.patterns.iter().cloned().collect(),
            current: None,
            found: VecDeque::new(),
        }))
    }
}

/// `GlobFunctionState`: the patterns still to glob, the glob being expanded, and the files it found that the scan
/// has not given yet (`GlobMultiFileList`'s expanded files).
struct GlobRun {
    patterns: VecDeque<(String, bool)>,
    current: Option<Box<dyn GlobFiles>>,
    found: VecDeque<String>,
}

impl GlobRun {
    /// `ExpandNextPathInternal`: more files, from the glob being expanded or the next pattern; false when there are no
    /// more.
    fn expand(&mut self) -> Result<bool> {
        loop {
            if let Some(glob) = &mut self.current {
                match glob.next_files()? {
                    Some(files) => {
                        self.found.extend(files);
                        return Ok(true);
                    }
                    None => self.current = None,
                }
            }
            let Some((pattern, literal)) = self.patterns.pop_front() else {
                return Ok(false);
            };
            if literal {
                self.found.push_back(pattern);
                return Ok(true);
            }
            self.current = Some(file_system::try_glob_files(&pattern)?);
        }
    }
}

impl TableUdfRun for GlobRun {
    /// `GlobFunction`: the first file of a chunk is fetched however many pages that takes (`ALWAYS_FETCH`), the rest
    /// only from what is already found (`FETCH_IF_AVAILABLE`).
    fn next(&mut self, output: &mut DataChunk) -> Result<()> {
        while self.found.is_empty() {
            if !self.expand()? {
                return Ok(());
            }
        }
        let count = self.found.len().min(STANDARD_VECTOR_SIZE);
        let files: Vec<String> = self.found.drain(..count).collect();
        output.column_mut(0).set_strs(files.iter().map(|file| file.as_bytes()));
        output.set_len(count);
        Ok(())
    }
}
