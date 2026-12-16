// Ported from cpp-baseline-httpfs/src/s3/s3_upload_session.cpp (`S3UploadSession`), s3_settings.cpp (`S3UploadConfig`,
// `S3UploadSizing`) and s3_provider.cpp (`S3MultipartUploadPolicy`), at the commit ../cpp-baseline pins
// (.github/config/extensions/httpfs.cmake) @ rust-port-baseline
//
//! An object written to S3 from its start (`S3UploadSession`). Writes come in order; they fill a buffered part, and a
//! part that is full goes up as a part of a multipart upload, which the first such part starts (`POST ?uploads`).
//! Closing the file puts the whole object in one PUT when it never filled a part, and otherwise sends the last part
//! and completes the upload. A failure is the upload's from then on; one whose outcome S3 knows (a status, not a
//! connection lost on a POST) aborts the multipart upload, so that no parts are left behind, as does a file dropped
//! without being closed (a failed COPY).
//!
//! The part sizes are C++'s: `s3_uploader_max_filesize` (80GB) and `s3_uploader_max_parts_per_file` (10000) choose
//! them, starting at 5 MiB and doubling eleven times over the parts (`PART_SIZE_TIERS`), or for R2 fixed at 8 MiB or
//! more. As in C++, writes from several threads go up at once: each sends its own parts, without the lock.

use super::{Operation, Requester, status_error, xml};
use crate::client;
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use pintaildb_common::{Error, ErrorKind, Result};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
/// `Storage::DEFAULT_BLOCK_SIZE + DEFAULT_BLOCK_HEADER_SIZE`: adaptive part sizes are multiples of it.
const BLOCK_SIZE: u64 = 256 * KIB;
/// `S3UploadConfig::PART_SIZE_TIERS`.
const PART_SIZE_TIERS: u64 = 11;
/// `S3UploadConfig::DEFAULT_MAX_FILESIZE`.
pub const DEFAULT_MAX_FILESIZE: u64 = 80_000_000_000;
/// `S3UploadConfig::DEFAULT_MAX_PARTS_PER_FILE`.
pub const DEFAULT_MAX_PARTS_PER_FILE: u64 = 10_000;

/// `S3MultipartPartSizeStrategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Strategy {
    /// parts grow, doubling over tiers of parts
    Adaptive,
    /// every part the same size (R2)
    Fixed,
}

/// `S3MultipartUploadPolicy`: what a provider allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    strategy: Strategy,
    minimum_part_size: u64,
    maximum_part_size: u64,
    maximum_part_count: u64,
    maximum_object_size: Option<u64>,
}

impl Policy {
    /// `S3Provider::GetMultipartUploadPolicy`: R2's for the R2 profile, AWS's otherwise.
    pub fn for_provider(r2: bool) -> Self {
        if r2 {
            Self {
                strategy: Strategy::Fixed,
                minimum_part_size: 8 * MIB,
                maximum_part_size: 5 * GIB - 5 * MIB,
                maximum_part_count: 10_000,
                maximum_object_size: Some(5 * 1024 * GIB - 5 * GIB),
            }
        } else {
            Self {
                strategy: Strategy::Adaptive,
                minimum_part_size: 5 * MIB,
                maximum_part_size: 5 * GIB,
                maximum_part_count: 10_000,
                maximum_object_size: None,
            }
        }
    }
}

/// `S3UploadConfig`: how big an upload may get, and its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub max_file_size: u64,
    pub max_parts: u64,
    strategy: Strategy,
    initial_part_size: u64,
    maximum_part_size: u64,
    growth_interval: u64,
}

/// `S3UploadSizing::PartSize`: the initial size doubled once for each `growth_interval` parts done.
fn part_size(initial: u64, growth_interval: u64, completed_parts: u64, maximum: u64) -> u64 {
    let mut result = initial;
    let mut doublings = completed_parts / growth_interval;
    while doublings > 0 && result < maximum {
        result = if result > maximum / 2 { maximum } else { result * 2 };
        doublings -= 1;
    }
    result
}

/// `S3UploadSizing::ScheduleCovers`: whether parts that start at `initial` reach `max_file_size` within `max_parts`.
fn schedule_covers(initial: u64, max_file_size: u64, max_parts: u64, growth_interval: u64, maximum: u64) -> bool {
    let mut capacity = 0u64;
    let mut completed = 0u64;
    while completed < max_parts {
        let size = part_size(initial, growth_interval, completed, maximum);
        let parts_at_size = growth_interval.min(max_parts - completed);
        if size > (max_file_size - capacity.min(max_file_size)) / parts_at_size {
            return true;
        }
        capacity += size * parts_at_size;
        if capacity >= max_file_size {
            return true;
        }
        completed += parts_at_size;
    }
    false
}

impl Config {
    /// `S3UploadConfig::Create`.
    pub fn new(max_file_size: u64, max_parts: u64, policy: Policy) -> Result<Self> {
        let invalid = |message: String| Error::new(ErrorKind::InvalidInput, message);
        if max_file_size == 0 {
            return Err(invalid("s3_uploader_max_filesize must be greater than zero".into()));
        }
        if max_parts == 0 || max_parts > policy.maximum_part_count {
            return Err(invalid(format!(
                "s3_uploader_max_parts_per_file must be between 1 and {}",
                policy.maximum_part_count
            )));
        }
        let required_part_size = max_file_size.div_ceil(max_parts);
        if required_part_size > policy.maximum_part_size {
            return Err(invalid(
                "s3_uploader_max_filesize exceeds the size supported by s3_uploader_max_parts_per_file".into(),
            ));
        }
        if policy
            .maximum_object_size
            .is_some_and(|maximum| max_file_size > maximum)
        {
            return Err(invalid(
                "s3_uploader_max_filesize exceeds the provider's maximum object size".into(),
            ));
        }
        let mut result = Self {
            max_file_size,
            max_parts,
            strategy: policy.strategy,
            initial_part_size: 0,
            maximum_part_size: policy.maximum_part_size,
            growth_interval: 0,
        };
        if policy.strategy == Strategy::Fixed {
            // `FixedPartSize`: the minimum doubled until it holds a part of the largest file
            let mut size = policy.minimum_part_size;
            while size < required_part_size && size <= policy.maximum_part_size / 2 {
                size *= 2;
            }
            result.initial_part_size = if size >= required_part_size {
                size
            } else {
                policy.maximum_part_size
            };
            return Ok(result);
        }
        result.growth_interval = max_parts.div_ceil(PART_SIZE_TIERS);
        // `InitialPartSize`: the smallest block multiple whose schedule covers the largest file
        let (mut lower, mut upper) = (
            policy.minimum_part_size / BLOCK_SIZE,
            policy.maximum_part_size / BLOCK_SIZE,
        );
        while lower < upper {
            let middle = lower + (upper - lower) / 2;
            if schedule_covers(
                middle * BLOCK_SIZE,
                max_file_size,
                max_parts,
                result.growth_interval,
                policy.maximum_part_size,
            ) {
                upper = middle;
            } else {
                lower = middle + 1;
            }
        }
        result.initial_part_size = lower * BLOCK_SIZE;
        Ok(result)
    }

    /// `TargetPartSize`: the size of the part after `reserved_parts`.
    fn target_part_size(&self, reserved_parts: u64) -> u64 {
        match self.strategy {
            Strategy::Fixed => self.initial_part_size,
            Strategy::Adaptive => part_size(
                self.initial_part_size,
                self.growth_interval,
                reserved_parts,
                self.maximum_part_size,
            ),
        }
    }

    /// `DirectPartSize`: a part taken straight from a write of `remaining` bytes, at least a whole target part.
    fn direct_part_size(&self, reserved_parts: u64, remaining: u64) -> u64 {
        match self.strategy {
            Strategy::Fixed => self.target_part_size(reserved_parts),
            Strategy::Adaptive => remaining.min(self.maximum_part_size),
        }
    }
}

/// `FailureDisposition`: whether S3 knows what became of a failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposition {
    /// the multipart upload can be aborted
    Definitive,
    /// a POST got no answer, or one that could not be read: aborting could undo what S3 did, so the upload is left
    Ambiguous,
}

fn io(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// `InitializationState`: the multipart upload's start, which the first part to go up makes and the others wait on.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum Initialization {
    #[default]
    NotStarted,
    InProgress,
    /// started, with this upload ID
    Started(String),
    Failed,
}

/// `LifecycleState`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    #[default]
    Active,
    Finalizing,
    Finalized,
    Aborted,
}

/// `CleanupState`: the abort of the multipart upload after a failure, which one operation makes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    #[default]
    None,
    InProgress,
    Complete,
}

/// What [`Upload`]'s lock guards.
#[derive(Debug, Default)]
struct State {
    next_offset: u64,
    /// the part being filled, and the size it is filled to
    buffered: Option<(Vec<u8>, u64)>,
    /// the ETag of each part reserved so far, empty until it went up
    etags: Vec<String>,
    initialization: Initialization,
    lifecycle: Lifecycle,
    /// the writes and the finalize under way
    active: usize,
    /// the first failure, which every call after gives
    failure: Option<Error>,
    /// what aborting the multipart upload said, if that failed too
    abort_error: Option<Error>,
    /// `abort_suppressed`: a failure whose outcome S3 may not know; the multipart upload is left
    ambiguous: bool,
    cleanup: Cleanup,
}

impl State {
    /// `LatchFailure`: the first failure kept.
    fn latch(&mut self, error: Error, disposition: Disposition) {
        if self.failure.is_none() {
            self.failure = Some(error);
        }
        if disposition == Disposition::Ambiguous {
            self.ambiguous = true;
        }
        if self.lifecycle == Lifecycle::Finalizing {
            self.lifecycle = Lifecycle::Active;
        }
    }

    /// `ThrowFailure`: the failure, with what the abort said when it failed too.
    fn failure(&self) -> Option<Error> {
        let mut error = self.failure.clone()?;
        if let Some(abort_error) = &self.abort_error {
            error.message = format!("{}\n\nAdditionally, {}", error.message, abort_error.message);
        }
        Some(error)
    }

    /// `ReservePart`: the number of the next part, within the parts allowed.
    fn reserve_part(&mut self, max_parts: u64) -> Result<u64> {
        if self.etags.len() as u64 >= max_parts {
            return Err(io(format!(
                "S3 upload exceeds the configured maximum of {max_parts} multipart parts"
            )));
        }
        self.etags.push(String::new());
        Ok(self.etags.len() as u64)
    }
}

/// A failed step of an upload: the error, and whether S3 knows what became of it.
type Failure = (Error, Disposition);
type StepResult<T> = std::result::Result<T, Failure>;

/// `S3UploadSession`. Writes may come from several threads at once, at the offsets they were given: each waits for
/// the writes before its offset, cuts its parts while it holds the lock, and sends them without it, so that the parts
/// of different writes go up at the same time. The first part to go up starts the multipart upload, which the others
/// wait for. After a failure, the last operation to end aborts the multipart upload, once.
#[derive(Debug)]
pub struct Upload {
    url: String,
    config: Config,
    state: Mutex<State>,
    changed: Condvar,
}

impl Upload {
    pub fn new(url: &str, config: Config) -> Self {
        Self {
            url: url.to_string(),
            config,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }

    /// The bytes written so far.
    pub fn written(&self) -> u64 {
        self.state.lock().next_offset
    }

    /// `BeginWriteOperation`: a write counted, unless the upload failed or ended.
    fn begin_write(&self) -> Result<()> {
        let mut state = self.state.lock();
        while state.failure.is_some() && state.cleanup != Cleanup::Complete {
            self.changed.wait(&mut state);
        }
        if let Some(failure) = state.failure() {
            return Err(failure);
        }
        match state.lifecycle {
            Lifecycle::Aborted => Err(io("Cannot write to an aborted S3 upload".into())),
            Lifecycle::Finalizing => Err(io("Concurrent S3 upload operations are not supported".into())),
            Lifecycle::Finalized => Err(io("Cannot write to a finalized S3 upload".into())),
            Lifecycle::Active => {
                state.active += 1;
                Ok(())
            }
        }
    }

    /// `ReleaseOperation`: an operation ended, with its failure if it failed. The failure, if the upload has one,
    /// once the multipart upload is aborted: by this operation, if it is the last.
    fn release(&self, requester: &Requester, failed: Option<Failure>) -> Result<()> {
        let mut state = self.state.lock();
        if let Some((error, disposition)) = failed {
            state.latch(error, disposition);
        }
        state.active -= 1;
        self.changed.notify_all();
        if state.failure.is_none() {
            return Ok(());
        }
        let mut abort = None;
        if state.active == 0 && state.cleanup == Cleanup::None {
            match &state.initialization {
                Initialization::Started(id) if !state.ambiguous => {
                    abort = Some(id.clone());
                    state.cleanup = Cleanup::InProgress;
                }
                _ => {
                    state.cleanup = Cleanup::Complete;
                    self.changed.notify_all();
                }
            }
        }
        let Some(upload_id) = abort else {
            while state.cleanup != Cleanup::Complete {
                self.changed.wait(&mut state);
            }
            return Err(state.failure().unwrap_or_else(|| io("S3 upload failed".into())));
        };
        drop(state);
        let abort_error = self.abort_upload(requester, &upload_id);
        let mut state = self.state.lock();
        if state.abort_error.is_none() {
            state.abort_error = abort_error;
        }
        state.cleanup = Cleanup::Complete;
        self.changed.notify_all();
        Err(state.failure().unwrap_or_else(|| io("S3 upload failed".into())))
    }

    /// The upload's failure, if it has one, as a step's.
    fn check_failed(&self) -> StepResult<()> {
        match &self.state.lock().failure {
            Some(failure) => Err((failure.clone(), Disposition::Definitive)),
            None => Ok(()),
        }
    }

    /// `S3UploadSession::Write`: `data` at `offset`, once the writes before it are in.
    pub(super) fn write(&self, requester: &Requester, data: &[u8], offset: u64) -> Result<()> {
        self.begin_write()?;
        let failed = self.write_parts(requester, data, offset).err();
        self.release(requester, failed)
    }

    fn write_parts(&self, requester: &Requester, data: &[u8], offset: u64) -> StepResult<()> {
        for (number, body) in self.prepare_write(data, offset)? {
            self.check_failed()?;
            self.upload_part(requester, number, body)?;
        }
        Ok(())
    }

    /// `PrepareWrite`: the parts `data` fills, numbered, and the rest buffered.
    fn prepare_write(&self, data: &[u8], offset: u64) -> StepResult<Vec<(u64, Bytes)>> {
        let definitive = |error| (error, Disposition::Definitive);
        let mut state = self.state.lock();
        while offset > state.next_offset && state.failure.is_none() {
            self.changed.wait(&mut state);
        }
        if let Some(failure) = &state.failure {
            return Err(definitive(failure.clone()));
        }
        if offset != state.next_offset {
            return Err(definitive(io(format!(
                "S3 writes must be sequential: expected offset {}, got {offset}",
                state.next_offset
            ))));
        }
        let size = data.len() as u64;
        if size > self.config.max_file_size - state.next_offset {
            return Err(definitive(io(format!(
                "S3 upload exceeds the configured maximum file size of {} bytes",
                self.config.max_file_size
            ))));
        }
        let max_parts = self.config.max_parts;
        let mut parts: Vec<(u64, Bytes)> = Vec::new();
        let mut input = 0usize;
        if !data.is_empty()
            && let Some((mut buffer, capacity)) = state.buffered.take()
        {
            if buffer.len() as u64 == capacity {
                parts.push((state.reserve_part(max_parts).map_err(definitive)?, Bytes::from(buffer)));
            } else {
                let copied = (capacity - buffer.len() as u64).min(size) as usize;
                buffer.extend_from_slice(&data[..copied]);
                input = copied;
                if buffer.len() as u64 == capacity && input < data.len() {
                    parts.push((state.reserve_part(max_parts).map_err(definitive)?, Bytes::from(buffer)));
                } else {
                    state.buffered = Some((buffer, capacity));
                }
            }
        }
        while input < data.len() {
            let remaining = (data.len() - input) as u64;
            let reserved = state.etags.len() as u64;
            let target = self.config.target_part_size(reserved);
            let buffer = if reserved == 0 {
                remaining <= target
            } else {
                remaining < target
            };
            if buffer {
                let mut part = Vec::with_capacity(target as usize);
                part.extend_from_slice(&data[input..]);
                state.buffered = Some((part, target));
                break;
            }
            let direct = self.config.direct_part_size(reserved, remaining) as usize;
            let number = state.reserve_part(max_parts).map_err(definitive)?;
            parts.push((number, Bytes::copy_from_slice(&data[input..input + direct])));
            input += direct;
        }
        state.next_offset += size;
        self.changed.notify_all();
        Ok(parts)
    }

    /// `EnsureMultipartUpload`: the upload's ID, starting it the first time; the others wait for that.
    fn ensure_multipart_upload(&self, requester: &Requester) -> StepResult<String> {
        {
            let mut state = self.state.lock();
            while state.initialization == Initialization::InProgress && state.failure.is_none() {
                self.changed.wait(&mut state);
            }
            if let Some(failure) = &state.failure {
                return Err((failure.clone(), Disposition::Definitive));
            }
            match &state.initialization {
                Initialization::Started(id) => return Ok(id.clone()),
                Initialization::Failed => {
                    return Err((
                        io("S3 multipart upload initialization failed".into()),
                        Disposition::Definitive,
                    ));
                }
                _ => state.initialization = Initialization::InProgress,
            }
        }
        let started = self.initialize_multipart_upload(requester);
        let mut state = self.state.lock();
        self.changed.notify_all();
        match started {
            Ok(id) => {
                state.initialization = Initialization::Started(id.clone());
                match &state.failure {
                    Some(failure) => Err((failure.clone(), Disposition::Definitive)),
                    None => Ok(id),
                }
            }
            Err((error, disposition)) => {
                state.initialization = Initialization::Failed;
                state.latch(error.clone(), disposition);
                Err((error, disposition))
            }
        }
    }

    /// `InitializeMultipartUpload`: `POST ?uploads`.
    fn initialize_multipart_upload(&self, requester: &Requester) -> StepResult<String> {
        let url = &self.url;
        let ambiguous = |what: &str| {
            (
                io(format!(
                    "S3 multipart upload initialization for \"{url}\" {what}; the request was not retried and cannot \
                     be aborted without an upload ID"
                )),
                Disposition::Ambiguous,
            )
        };
        let response = requester
            .try_send(url, Operation::CreateMultipart, &[("uploads", "")], &[], Bytes::new())
            .map_err(|error| (error, Disposition::Definitive))?
            .map_err(|_| ambiguous("has an unknown outcome because the response was not received"))?;
        if !(200..300).contains(&response.status) {
            return Err((
                status_error(&requester.params(), &response, Operation::CreateMultipart, url),
                Disposition::Definitive,
            ));
        }
        match xml::parse_upload_response(&String::from_utf8_lossy(&response.body)) {
            None => Err(ambiguous("returned malformed XML")),
            Some(xml::UploadResponse::Initiated(id)) => Ok(id),
            Some(_) => Err(ambiguous("returned an unrecognized response")),
        }
    }

    /// `RunUploadRequest`: a PUT, with C++'s error when no answer came.
    fn put(
        &self,
        requester: &Requester,
        operation: Operation,
        query: &[(&str, &str)],
        body: Bytes,
    ) -> StepResult<client::Response> {
        requester
            .try_send(&self.url, operation, query, &[], body)
            .map_err(|error| (error, Disposition::Definitive))?
            .map_err(|error| {
                (
                    io(format!(
                        "S3 upload request for \"{}\" could not be completed: {}",
                        self.url, error.0
                    )),
                    Disposition::Definitive,
                )
            })
    }

    /// `UploadPart`: part `number`, whose ETag is kept for the completion.
    fn upload_part(&self, requester: &Requester, number: u64, body: Bytes) -> StepResult<()> {
        let upload_id = self.ensure_multipart_upload(requester)?;
        self.check_failed()?;
        let number_text = number.to_string();
        let response = self.put(
            requester,
            Operation::UploadPart,
            &[("partNumber", &number_text), ("uploadId", &upload_id)],
            body,
        )?;
        if response.status != 200 {
            return Err((
                status_error(&requester.params(), &response, Operation::UploadPart, &self.url),
                Disposition::Definitive,
            ));
        }
        let etag = response.header("ETag").unwrap_or_default();
        if etag.is_empty() {
            return Err((
                io("Unexpected response when uploading to S3".into()),
                Disposition::Definitive,
            ));
        }
        // `StorePartETag`
        let mut state = self.state.lock();
        if let Some(failure) = &state.failure {
            return Err((failure.clone(), Disposition::Definitive));
        }
        state.etags[number as usize - 1] = etag.to_string();
        Ok(())
    }

    /// `CompleteMultipartUpload`.
    fn complete(&self, requester: &Requester) -> StepResult<()> {
        // `GetMultipartSnapshot`
        let (upload_id, etags) = {
            let state = self.state.lock();
            if state.etags.iter().any(String::is_empty) {
                return Err((
                    io("S3 multipart upload is missing a completed part".into()),
                    Disposition::Definitive,
                ));
            }
            let Initialization::Started(id) = &state.initialization else {
                return Err((
                    io("S3 multipart upload was not initialized".into()),
                    Disposition::Definitive,
                ));
            };
            (id.clone(), state.etags.clone())
        };
        let url = &self.url;
        let ambiguous = |what: &str| {
            (
                io(format!(
                    "S3 multipart upload completion for \"{url}\" {what}; the request was not retried or aborted"
                )),
                Disposition::Ambiguous,
            )
        };
        let body = xml::complete_multipart_upload(&etags);
        let response = requester
            .try_send(
                url,
                Operation::CompleteMultipart,
                &[("uploadId", &upload_id)],
                &[],
                Bytes::from(body),
            )
            .map_err(|error| (error, Disposition::Definitive))?
            .map_err(|_| ambiguous("has an unknown outcome because the response was not received"))?;
        if !(200..300).contains(&response.status) {
            return Err((
                status_error(&requester.params(), &response, Operation::CompleteMultipart, url),
                Disposition::Definitive,
            ));
        }
        match xml::parse_upload_response(&String::from_utf8_lossy(&response.body)) {
            None => Err(ambiguous("returned malformed XML")),
            Some(xml::UploadResponse::Completed) => Ok(()),
            Some(xml::UploadResponse::Error(error)) => {
                let code = if error.code.is_empty() {
                    "S3 returned an embedded error"
                } else {
                    &error.code
                };
                let separator = if error.message.is_empty() { "" } else { ": " };
                Err((
                    Error::new(
                        ErrorKind::Http,
                        format!(
                            "S3 multipart upload completion for \"{url}\" failed: {code}{separator}{}",
                            error.message
                        ),
                    ),
                    Disposition::Definitive,
                ))
            }
            Some(_) => Err(ambiguous("returned an unrecognized response")),
        }
    }

    /// `S3UploadSession::Finalize`: the object as written, in one PUT or by completing the multipart upload.
    pub(super) fn finish(&self, requester: &Requester) -> Result<()> {
        // `BeginFinalize`
        let buffered = {
            let mut state = self.state.lock();
            while state.failure.is_some() && state.cleanup != Cleanup::Complete {
                self.changed.wait(&mut state);
            }
            if let Some(failure) = state.failure() {
                return Err(failure);
            }
            match state.lifecycle {
                Lifecycle::Aborted => return Err(io("Cannot finalize an aborted S3 upload".into())),
                Lifecycle::Finalized => return Ok(()),
                Lifecycle::Finalizing => {
                    return Err(io("Concurrent S3 upload operations are not supported".into()));
                }
                Lifecycle::Active if state.active > 0 => {
                    return Err(io("Concurrent S3 upload operations are not supported".into()));
                }
                Lifecycle::Active => {
                    state.lifecycle = Lifecycle::Finalizing;
                    state.active += 1;
                    state.buffered.take().map(|(buffer, _)| Bytes::from(buffer))
                }
            }
        };
        match self.finish_inner(requester, buffered) {
            Ok(()) => {
                // `FinishFinalize`
                let mut state = self.state.lock();
                state.active -= 1;
                state.lifecycle = Lifecycle::Finalized;
                self.changed.notify_all();
                Ok(())
            }
            Err(failure) => self.release(requester, Some(failure)),
        }
    }

    fn finish_inner(&self, requester: &Requester, buffered: Option<Bytes>) -> StepResult<()> {
        let multipart = !self.state.lock().etags.is_empty();
        if !multipart {
            let response = self.put(requester, Operation::Put, &[], buffered.unwrap_or_default())?;
            if response.status != 200 && response.status != 201 {
                return Err((
                    status_error(&requester.params(), &response, Operation::Put, &self.url),
                    Disposition::Definitive,
                ));
            }
            return Ok(());
        }
        if let Some(buffered) = buffered {
            let number = self
                .state
                .lock()
                .reserve_part(self.config.max_parts)
                .map_err(|error| (error, Disposition::Definitive))?;
            self.upload_part(requester, number, buffered)?;
        }
        self.check_failed()?;
        self.complete(requester)
    }

    /// `AbortMultipartUpload`: what went wrong aborting the multipart upload `upload_id`, if anything did.
    fn abort_upload(&self, requester: &Requester, upload_id: &str) -> Option<Error> {
        match requester.try_send(
            &self.url,
            Operation::AbortMultipart,
            &[("uploadId", upload_id)],
            &[],
            Bytes::new(),
        ) {
            Ok(Ok(response)) if response.status == 204 => None,
            Ok(Ok(response)) => {
                let status = status_error(&requester.params(), &response, Operation::AbortMultipart, &self.url);
                Some(Error::new(
                    status.kind,
                    format!("Failed to abort S3 multipart upload: {}", status.message),
                ))
            }
            Ok(Err(_)) | Err(_) => Some(io(format!(
                "Failed to abort S3 multipart upload for \"{}\": the cleanup request could not be completed",
                self.url
            ))),
        }
    }

    /// `S3UploadSession::Abort`: a file dropped before it was finished; its multipart upload, if any, aborted. A
    /// failed upload was cleaned up when it failed.
    pub(super) fn abandon(&mut self, requester: &Requester) {
        let state = self.state.get_mut();
        if state.failure.is_some() || matches!(state.lifecycle, Lifecycle::Finalized | Lifecycle::Aborted) {
            return;
        }
        state.buffered = None;
        state.lifecycle = Lifecycle::Aborted;
        if let Initialization::Started(id) = &state.initialization
            && !state.ambiguous
        {
            let id = id.clone();
            self.abort_upload(requester, &id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_sizes_are_cpp_s() {
        // AWS: parts of 5 MiB doubling over tiers of 910, enough for 80GB in 10000 parts
        let config = Config::new(
            DEFAULT_MAX_FILESIZE,
            DEFAULT_MAX_PARTS_PER_FILE,
            Policy::for_provider(false),
        )
        .unwrap();
        assert_eq!(config.growth_interval, 910);
        assert_eq!(config.target_part_size(0), 5 * MIB);
        assert_eq!(config.target_part_size(909), 5 * MIB);
        assert_eq!(config.target_part_size(910), 10 * MIB);
        assert_eq!(config.direct_part_size(0, 7 * GIB), 5 * GIB);
        // ten parts are ten tiers of one, doubling each part: 5 MiB is enough for 1GB
        let config = Config::new(1_000_000_000, 10, Policy::for_provider(false)).unwrap();
        assert_eq!(config.growth_interval, 1);
        assert_eq!(
            (config.target_part_size(0), config.target_part_size(3)),
            (5 * MIB, 40 * MIB)
        );
        // one part must hold the whole file, a block multiple
        let config = Config::new(100_000_000, 1, Policy::for_provider(false)).unwrap();
        assert_eq!(
            config.initial_part_size,
            100_000_000u64.div_ceil(BLOCK_SIZE) * BLOCK_SIZE
        );
        // R2: fixed parts, of 8 MiB or what the largest file needs
        let config = Config::new(
            DEFAULT_MAX_FILESIZE,
            DEFAULT_MAX_PARTS_PER_FILE,
            Policy::for_provider(true),
        )
        .unwrap();
        assert_eq!(config.target_part_size(0), 8 * MIB);
        assert_eq!(config.target_part_size(5000), 8 * MIB);
        let error = |size, parts| {
            Config::new(size, parts, Policy::for_provider(false))
                .unwrap_err()
                .message
        };
        assert_eq!(error(0, 10), "s3_uploader_max_filesize must be greater than zero");
        assert_eq!(
            error(10, 0),
            "s3_uploader_max_parts_per_file must be between 1 and 10000"
        );
        assert_eq!(
            error(100 * GIB, 1),
            "s3_uploader_max_filesize exceeds the size supported by s3_uploader_max_parts_per_file"
        );
        assert_eq!(
            Config::new(6 * 1024 * GIB, 10_000, Policy::for_provider(true))
                .unwrap_err()
                .message,
            "s3_uploader_max_filesize exceeds the provider's maximum object size"
        );
    }
}
