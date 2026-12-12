//! What the eval of worker diagnoses needs: checking an answer ([`gate`]) and telling a
//! repeated failure from a new one ([`signature`]). The cost cap lives with the worker
//! (`crate::worker::meter`), because the parent enforces it.

pub mod gate;
pub mod signature;
