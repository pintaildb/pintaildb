//! The messages of the control plane, in Protobuf, as the bodies of Flight actions; and the ticket of a stream. A
//! worker runs only envelopes of its own build, which registering checks, so an [`Outcome`] carries its error as that
//! build writes it.

use pintaildb_common::{Error, ErrorKind};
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

/// Remote files for a worker to open, with the credentials it has.
#[derive(Clone, PartialEq, Message)]
pub struct Look {
    #[prost(string, repeated, tag = "1")]
    pub paths: Vec<String>,
}

/// What a worker found, for each path of a [`Look`].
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
}

#[derive(Clone, PartialEq, Message)]
pub struct RunFragment {
    #[prost(bytes = "vec", tag = "1")]
    pub envelope: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    pub inputs: Vec<Input>,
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
}

impl Outcome {
    pub fn of(result: pintaildb_common::Result<()>) -> Self {
        Self {
            error: result
                .err()
                .map(|error| postcard::to_stdvec(&error).expect("an error is written")),
        }
    }

    pub fn into_result(self) -> pintaildb_common::Result<()> {
        match self.error {
            None => Ok(()),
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
        assert_eq!(Outcome::of(Ok(())).into_result(), Ok(()));
        let error = Error::new(ErrorKind::Conversion, "no number");
        let bytes = Outcome::of(Err(error.clone())).encode_to_vec();
        assert_eq!(Outcome::decode(bytes.as_slice()).unwrap().into_result(), Err(error));
    }
}
