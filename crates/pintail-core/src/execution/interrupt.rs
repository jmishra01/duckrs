//! What stops the query running on this thread (its interrupt flag and deadline): [`pintail_common::interrupt`],
//! under the name the executor and the client know it by.

pub use pintail_common::interrupt::{
    INTERRUPT_MESSAGE, InterruptHandle, InterruptState, check, current, state, with_deadline, with_state,
};
