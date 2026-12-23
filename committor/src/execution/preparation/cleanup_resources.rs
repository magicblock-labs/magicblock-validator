use crate::shared::tasks::buffer_task::BufferCleanup;

/// Resources acquired by one preparation attempt, retained across cancellation.
#[derive(Debug, Default)]
#[cfg_attr(test, derive(Clone))]
pub(crate) struct CleanupResources {
    pub(crate) buffers: Vec<BufferCleanup>,
    pub(crate) uniqueness_nonce: Option<u64>,
}
