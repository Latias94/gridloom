#![no_std]
#![forbid(unsafe_code)]
//! Pure-Rust `#![no_std]` + `alloc` headless Data Grid & `TreeGrid` kernel.
//!
//! `gridloom-core` has zero third-party runtime dependencies and is strictly
//! monomorphic (`Send + Sync`, no business row generics, no host borrows).

extern crate alloc;

pub mod axis;
pub mod clipboard;
pub mod column;
pub mod edit;
pub mod error;
pub mod geometry;
pub mod id;
pub mod interaction;
pub mod pipeline;
pub mod plan;
pub mod selection;
pub mod source;
pub mod table_view;
pub mod tree;
pub mod units;
