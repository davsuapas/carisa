//! Skill definitions and helpers for the Carisa agent platform.
//!
//! The module defines platform and domain skills in `types`, parses markdown
//! domain skills in `markdown`, renders prompt data through the registry in
//! `manager`, and exposes errors in `error`.
//!
//! # Examples
//!
//! ## Domain skill from markdown
//!
//! ```markdown
//! ---
//! id: support-agent
//! title: Support Agent
//! description: Responds to user support requests.
//! version: 1.0.0
//! ---
//! Step 1: identify the issue.
//! Step 2: suggest a safe response.
//! ```
//!
//! ```rust
//! use carisa_core::DomainSkill;
//!
//! let skill = DomainSkill::from_markdown(
//!   "---\n\
//!   id: support-agent\n\
//!   title: Support Agent\n\
//!   description: Responds to user support requests.\n\
//!   version: 1.0.0\n\
//!   ---\n\
//!   Step 1: identify the issue.\n\
//!   Step 2: suggest a safe response.\n",
//! )
//! .expect("valid skill markdown");
//!
//! assert_eq!(skill.id(), "support-agent");
//! ```
//!
//! # Concepts
//!
//! - **Concept: Platform skill.** A built-in capability that ships with the
//!   runtime and is intended for core behavior and bootstrap scenarios.
//! - **Concept: Domain skill.** A user-defined or imported skill that
//!   represents custom behavior for a specific domain, typically created via
//!   the builder API or parsed from markdown.
//!
//! # Behavior
//!
//! ## Registry and prompt data
//!
//! The registry that coordinates them keeps a single index of both kinds and
//! exposes the prompt data needed during orchestration. Both skill kinds may
//! declare tool names with `.tools([...])`; those names are deduplicated and
//! validated when the skill is built.
//!
//! ## Tool enablement
//!
//! A tool declared on the platform or directly on an agent is always enabled
//! and carries no skill hints. A tool declared only by skills is enabled when
//! at least one declaring skill is loaded at the start of the turn: initially
//! that means a platform skill with `always_load` set, while other platform
//! skills and domain skills stay unloaded until skill loading exists. The
//! tool's description lists every declaring skill as a hint. See
//! [`crate::tools`] for the complete authoring and configuration guide.

// Skill loading and markdown parsing errors.
pub mod error;
// Skill registry and prompt rendering.
pub mod manager;
// Markdown parser for domain skills.
pub mod markdown;
// Skill and skill metadata definitions and builders.
pub mod types;

pub use error::{LoadSkillError, MarkdownSkillError};
pub use types::{
  DomainSkill, DomainSkillBuilder, PlatformSkill, PlatformSkillBuilder,
  SkillMetadata,
};
