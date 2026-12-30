//! The messages of the control plane, in Protobuf, as the bodies of Flight actions; and the ticket of a stream. A
//! worker runs only envelopes of its own build, which registering checks, so an [`Outcome`] carries its error as that
//! build writes it.

use pintaildb_common::{Error, ErrorKind};
use pintaildb_core::execution::file_versions::SeenVersion;
use pintaildb_core::execution::profiler::PlanReport;
use prost::Message;

/// The action that registers a worker with the coordinator: [`Register`], answered by [`Registered`].
pub const REGISTER: &str = "pintaildb.register";
/// The action that says a worker is alive: [`Heartbeat`], answered by [`HeartbeatAnswer`].
pub const HEARTBEAT: &str = "pintaildb.heartbeat";
/// The action that runs a worker's share of a cut: [`Run`], answered by [`Outcome`] once it has ended.
pub const RUN: &str = "pintaildb.run";
/// The action the coordinator calls a worker with before it takes it: without a body, and an empty answer
pub const PING: &str = "pintaildb.ping";
/// The action that asks a worker what it finds of remote files: [`Look`], answered by [`Looked`].
pub const LOOK: &str = "pintaildb.look";

/// The action that gives a worker rights for a run it has in place of those that end: [`Renew`], with an empty answer.
pub const RENEW: &str = "pintaildb.renew";

/// The right to read a remote file: URLs that are good for a while. They are secrets.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct Grant {
    /// the file, as the query names it
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(string, tag = "2")]
    pub get: String,
    /// what a HEAD goes to, or nothing where that is the same
    #[prost(string, tag = "3")]
    pub head: String,
}

impl std::fmt::Debug for Grant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grant")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// New rights for a run.
#[derive(Clone, PartialEq, Message)]
pub struct Renew {
    #[prost(fixed64, tag = "1")]
    pub coordinator: u64,
    #[prost(uint64, tag = "2")]
    pub run: u64,
    #[prost(message, repeated, tag = "3")]
    pub grants: Vec<Grant>,
}

/// Remote files for a worker to open.
#[derive(Clone, PartialEq, Message)]
pub struct Look {
    #[prost(message, repeated, tag = "1")]
    pub grants: Vec<Grant>,
}

/// What a worker found, for each file of a [`Look`].
#[derive(Clone, PartialEq, Message)]
pub struct Looked {
    #[prost(message, repeated, tag = "1")]
    pub files: Vec<Seen>,
}

/// A remote file as a process finds it.
#[derive(Clone, PartialEq, Message)]
pub struct Seen {
    #[prost(uint64, tag = "1")]
    pub size: u64,
    /// its version tag (the ETag), or nothing
    #[prost(string, tag = "2")]
    pub version: String,
    /// in microseconds since 1970
    #[prost(int64, optional, tag = "3")]
    pub last_modified: Option<i64>,
    /// why it was not found, or nothing
    #[prost(string, tag = "4")]
    pub error: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Register {
    /// where the worker listens
    #[prost(string, tag = "1")]
    pub address: String,
    /// the build that the fragments it can run are of
    #[prost(string, tag = "2")]
    pub build: String,
    /// its working directory, which relative paths are relative to
    #[prost(string, tag = "3")]
    pub directory: String,
    #[prost(uint64, tag = "4")]
    pub threads: u64,
    /// its memory limit in bytes, for all the queries it runs
    #[prost(uint64, optional, tag = "5")]
    pub memory: Option<u64>,
    /// whether it has somewhere to spill to beyond that
    #[prost(bool, optional, tag = "6")]
    pub spills: Option<bool>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Registered {
    /// how often the coordinator wants to hear from the worker
    #[prost(uint64, tag = "1")]
    pub heartbeat_milliseconds: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Heartbeat {
    #[prost(string, tag = "1")]
    pub address: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct HeartbeatAnswer {
    /// whether the coordinator knows the worker; one it doesn't (it restarted, or gave the worker up) registers again
    #[prost(bool, tag = "1")]
    pub known: bool,
}

/// One worker's share of a cut.
#[derive(Clone, PartialEq, Message)]
pub struct Run {
    /// which coordinator this is, and which of its runs
    #[prost(fixed64, tag = "1")]
    pub coordinator: u64,
    #[prost(uint64, tag = "2")]
    pub run: u64,
    /// the query number of the cut's exchanges
    #[prost(uint64, tag = "3")]
    pub query: u64,
    #[prost(message, repeated, tag = "4")]
    pub fragments: Vec<RunFragment>,
    /// the exchanges those fragments write
    #[prost(message, repeated, tag = "5")]
    pub outputs: Vec<Output>,
    /// the rights to the remote files those fragments read
    #[prost(message, repeated, tag = "6")]
    pub grants: Vec<Grant>,
    /// whether the worker is to say what the operators of the fragments did
    #[prost(bool, tag = "7")]
    pub profiled: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct RunFragment {
    #[prost(bytes = "vec", tag = "1")]
    pub envelope: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    pub inputs: Vec<Input>,
    /// its place in the cut
    #[prost(uint64, tag = "3")]
    pub number: u64,
}

/// What the operators of a fragment did.
#[derive(Clone, PartialEq, Message)]
pub struct FragmentReport {
    /// the [`RunFragment::number`] of the fragment
    #[prost(uint64, tag = "1")]
    pub number: u64,
    /// a [`PlanReport`], in postcard
    #[prost(bytes = "vec", tag = "2")]
    pub report: Vec<u8>,
}

/// A partition of an exchange that a fragment reads.
#[derive(Clone, PartialEq, Message)]
pub struct Input {
    #[prost(uint32, tag = "1")]
    pub exchange: u32,
    #[prost(uint64, tag = "2")]
    pub partition: u64,
    #[prost(uint64, tag = "3")]
    pub partitions: u64,
    #[prost(uint64, tag = "4")]
    pub byte_cap: u64,
    /// the workers that write the exchange, each of which has some of the partition's rows
    #[prost(string, repeated, tag = "5")]
    pub writers: Vec<String>,
}

/// An exchange, as far as one worker writes it.
#[derive(Clone, PartialEq, Message)]
pub struct Output {
    #[prost(uint32, tag = "1")]
    pub exchange: u32,
    #[prost(uint64, tag = "2")]
    pub partitions: u64,
    /// how many of this worker's fragments write it
    #[prost(uint64, tag = "3")]
    pub producers: u64,
    #[prost(uint64, tag = "4")]
    pub byte_cap: u64,
}

/// How a worker's share of a cut went.
#[derive(Clone, PartialEq, Message)]
pub struct Outcome {
    /// its error, in postcard; none when it went well
    #[prost(bytes = "vec", optional, tag = "1")]
    pub error: Option<Vec<u8>>,
    /// of a profiled run that went well, what each fragment did
    #[prost(message, repeated, tag = "2")]
    pub reports: Vec<FragmentReport>,
    /// of a run that went well, the files its fragments opened
    #[prost(message, repeated, tag = "3")]
    pub files: Vec<OpenedFile>,
}

/// A file that a worker opened, and which version of it that was.
#[derive(Clone, PartialEq, Message)]
pub struct OpenedFile {
    #[prost(string, tag = "1")]
    pub path: String,
    #[prost(uint64, tag = "2")]
    pub size: u64,
    #[prost(string, tag = "3")]
    pub tag: String,
    #[prost(int64, optional, tag = "4")]
    pub last_modified: Option<i64>,
}

/// What the fragments of a worker's share did, by their number, and the files they opened.
pub type Did = (Vec<(u64, PlanReport)>, Vec<(String, SeenVersion)>);

impl Outcome {
    /// Of a run that ended with `result`.
    pub fn of(result: pintaildb_common::Result<Did>) -> Self {
        match result {
            Ok((reports, files)) => Self {
                error: None,
                reports: reports
                    .into_iter()
                    .map(|(number, report)| FragmentReport {
                        number,
                        report: postcard::to_stdvec(&report).expect("a report is written"),
                    })
                    .collect(),
                files: files
                    .into_iter()
                    .map(|(path, version)| OpenedFile {
                        path,
                        size: version.size,
                        tag: version.tag,
                        last_modified: version.last_modified,
                    })
                    .collect(),
            },
            Err(error) => Self {
                error: Some(postcard::to_stdvec(&error).expect("an error is written")),
                reports: Vec::new(),
                files: Vec::new(),
            },
        }
    }

    pub fn into_result(self) -> pintaildb_common::Result<Did> {
        match self.error {
            // (a report only feeds what a profile shows: one that can't be read fails no query)
            None => {
                let reports = self.reports.into_iter();
                let reports = reports
                    .filter_map(|report| Some((report.number, postcard::from_bytes(&report.report).ok()?)))
                    .collect();
                let files = self.files.into_iter().map(|file| {
                    let version = SeenVersion {
                        size: file.size,
                        tag: file.tag,
                        last_modified: file.last_modified,
                    };
                    (file.path, version)
                });
                Ok((reports, files.collect()))
            }
            Some(bytes) => Err(postcard::from_bytes(&bytes)
                .unwrap_or_else(|_| Error::new(ErrorKind::Serialization, "a worker failed with an unreadable error"))),
        }
    }
}

/// Which frames a stream gives: one partition of an exchange, as far as the worker asked wrote it.
#[derive(Clone, PartialEq, Message)]
pub struct StreamTicket {
    #[prost(fixed64, tag = "1")]
    pub coordinator: u64,
    #[prost(uint64, tag = "2")]
    pub run: u64,
    #[prost(uint32, tag = "3")]
    pub exchange: u32,
    #[prost(uint64, tag = "4")]
    pub partition: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_keeps_its_error() {
        let reports = vec![(3, PlanReport::default())];
        let version = SeenVersion {
            size: 7,
            tag: "\"tag\"".into(),
            last_modified: Some(8),
        };
        let did = (reports, vec![("s3://bucket/file".to_string(), version)]);
        assert_eq!(Outcome::of(Ok(did.clone())).into_result(), Ok(did));
        let error = Error::new(ErrorKind::Conversion, "no number");
        let bytes = Outcome::of(Err(error.clone())).encode_to_vec();
        assert_eq!(Outcome::decode(bytes.as_slice()).unwrap().into_result(), Err(error));
    }
}
