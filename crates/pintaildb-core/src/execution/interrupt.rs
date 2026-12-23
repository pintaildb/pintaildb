//! What stops the query running on this thread (its interrupt flag and deadline): [`pintaildb_common::interrupt`],
//! under the name the executor and the client know it by.

pub use pintaildb_common::interrupt::{
    INTERRUPT_MESSAGE, InterruptHandle, InterruptState, check, current, state, with_deadline, with_state, with_work,
};
