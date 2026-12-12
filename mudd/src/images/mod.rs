//! Image storage and generation module
//!
//! Provides:
//! - Content-addressed image storage (like code_store)
//! - Room image generation pipeline

mod generate;
mod jobs;
mod openai;
mod store;

pub(crate) use generate::ArtKind;
pub use jobs::{ImageJob, ImageJobs};
pub(crate) use openai::OpenAiImages;
pub use store::{ImageData, ImageStore};
