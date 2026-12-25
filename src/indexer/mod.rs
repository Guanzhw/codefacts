//! Tree-sitter indexing pipeline: parse source files and build source facts.

pub(crate) mod delegates;
pub mod endpoints;
pub mod extractor;
pub(crate) mod go_data;
pub(crate) mod go_fields;
pub(crate) mod go_receiver;
mod lua_bytes;
pub mod markdown;
pub(crate) mod member_syntax;
pub(crate) mod method_review;
pub(crate) mod module_sites;
pub mod parser;
pub mod pipeline;
pub(crate) mod python_receiver;
pub(crate) mod rust_receiver;
pub(crate) mod ts_receiver;

pub use extractor::Extractor;
pub use parser::CodeParser;
pub use pipeline::{IndexOptions, IndexResult, IndexingPipeline};
