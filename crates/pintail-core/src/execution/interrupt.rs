//! The deadline of the query running on this thread: [`pintail_common::interrupt`], under the name the executor
//! and the client know it by.

pub use pintail_common::interrupt::{check, current, with_deadline};
