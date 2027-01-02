//! Block clustering (`pageindex/flash/blocks`): lines in reading order extend
//! nearby compatible blocks or open new ones; two-line "heading + body"
//! blocks whose first line is a section keyword are split.

pub mod build;
pub mod join_rules;

pub use build::cluster_lines_into_blocks;
pub use join_rules::{section_heading_trie, BlockClusterContext};
