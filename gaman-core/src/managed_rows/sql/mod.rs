//! Dialect-specific SQL for checked managed-row writes and ownership guards.

mod render;

pub use render::render;
pub(crate) use render::{
    json_predicate, literal, quote_ident, quote_qualified, render_with_schema,
};
