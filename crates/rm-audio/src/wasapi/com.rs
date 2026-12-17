//! COM initialization and RAII guards (`CoInitializeEx`, `ComGuard`).
//!
//! Placeholder for the first commit. This file is one of the few places where
//! `unsafe` is authorised (§6.3); every `unsafe` block must carry a `// SAFETY:`
//! comment with the three required components.
//!
//! // TODO (rm-audio): implement the CoInitializeEx / ComGuard wrappers in Step 5 of §10.
