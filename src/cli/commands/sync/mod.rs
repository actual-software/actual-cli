mod adr_utils;
mod cache;
mod pipeline;
mod v2_output;
mod write;

use crate::cli::args::SyncArgs;
use crate::error::ActualError;
pub(crate) use cache::compute_repo_key;
pub(crate) use pipeline::{resolve_cwd, run_sync, run_sync_with_probe};
pub use write::{confirm_and_write, SyncResult};

pub fn exec(args: &SyncArgs) -> Result<(), ActualError> {
    eprintln!(
        "warning: `actual adr-bot` is deprecated and will be removed in a later release. \
         Write new decisions with `actual adr create`. To have the checks enforce the ADRs \
         adr-bot wrote, run `actual adr normalize --all --legacy`, which asks which ones \
         to enforce. See https://docs.actual.ai/guides/context-files-with-adr-bot"
    );
    super::sync_wiring::sync_run(args)
}
