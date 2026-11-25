//! Conservative drive-root delta ingestion for organizational inventory.
//!
//! Use a dedicated inventory store bound by the caller to one account and drive.
//! The caller owns root validation, feed completion, orphan reconciliation and
//! checkpointing. These pages are for inventory and require further qualification
//! before the resulting store can be used to plan file operations.

use oneup_graph::{DriveItem, Page};
use oneup_rules::ExcludeSet;
use oneup_store::Store;

use crate::ingest::{self, Mode, Tally};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Blocked {
    #[error("Sign in again to read the organizational drive")]
    Reauthenticate,
    #[error("The organization requires additional sign-in claims")]
    ClaimsChallenge,
    #[error("Access to the organizational drive was denied")]
    AccessDenied,
    #[error("The organizational drive or a requested item could not be found")]
    VisibilityUnknown,
    #[error("The organizational change position expired")]
    CursorExpired,
    #[error("A removal from the organizational change feed could not be verified")]
    UnverifiedRemoval,
    #[error("The organizational change feed returned an incomplete item")]
    IncompleteItem,
    #[error("The organizational change feed and inventory disagree about the drive root")]
    RootMismatch,
    #[error("The organizational change feed did not provide one continuation link")]
    InvalidContinuation,
    #[error("The organizational change feed page exceeded the response size limit")]
    ResponseTooLarge,
    #[error("The organizational change feed returned HTTP {0}")]
    Response(u16),
    #[error("Could not read the organizational change feed")]
    Unavailable,
}

impl From<oneup_graph::Error> for Blocked {
    fn from(error: oneup_graph::Error) -> Self {
        match error {
            oneup_graph::Error::ClaimsChallenge => return Self::ClaimsChallenge,
            oneup_graph::Error::ResponseTooLarge => return Self::ResponseTooLarge,
            _ => {}
        }
        match error.status() {
            Some(401) => Self::Reauthenticate,
            Some(403) => Self::AccessDenied,
            Some(404) => Self::VisibilityUnknown,
            Some(410) => Self::CursorExpired,
            Some(status) => Self::Response(status),
            // Keep Graph errors out of inventory diagnostics. Response bodies
            // and request URLs can carry claims challenges or cursor tokens.
            None if matches!(error, oneup_graph::Error::NotSignedIn | oneup_graph::Error::Auth(_)) => {
                Self::Reauthenticate
            }
            None => Self::Unavailable,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Blocked(#[from] Blocked),
    #[error(transparent)]
    Store(#[from] oneup_store::Error),
}

fn populated(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn verify(item: &DriveItem, root_id: &str) -> Result<(), Blocked> {
    // Graph can represent permission or scope loss with a deleted facet.
    // Even a tombstone with a name or a deletion state is held until the
    // meaning of organizational removals has been qualified.
    if item.is_deleted() {
        return Err(Blocked::UnverifiedRemoval);
    }
    if item.is_root() != (item.id == root_id) {
        return Err(Blocked::RootMismatch);
    }
    let has_location = item.is_root() || populated(item.parent_id());
    let has_kind =
        if item.is_root() { item.is_folder() } else { item.is_folder() || item.is_package() || item.file.is_some() };
    let has_file_version =
        item.file.is_none() || (item.size.is_some_and(|size| size >= 0) && populated(item.e_tag.as_deref()));
    if item.id.is_empty() || !populated(item.name.as_deref()) || !has_location || !has_kind || !has_file_version {
        return Err(Blocked::IncompleteItem);
    }
    Ok(())
}

/// Checks an entire organizational drive-root delta page before writing its
/// live entries to the inventory, in their feed order. The bound `root_id`
/// comes from the caller's drive metadata. On failure the page writes no rows
/// and the caller must stop consuming that feed until it can reconcile it.
/// This does not write a cursor, including on a successful final page.
pub fn apply_delta_page(
    store: &mut Store,
    rules: &ExcludeSet,
    root_id: &str,
    response: oneup_graph::Result<&Page>,
) -> Result<Tally, Error> {
    let page = response.map_err(Blocked::from)?;
    if root_id.is_empty() {
        return Err(Blocked::RootMismatch.into());
    }
    let valid_continuation = match (&page.next_link, &page.delta_link) {
        (Some(link), None) | (None, Some(link)) => !link.is_empty(),
        _ => false,
    };
    if !valid_continuation {
        return Err(Blocked::InvalidContinuation.into());
    }
    for item in &page.value {
        verify(item, root_id)?;
    }
    let outcome = store.write(|ops| {
        if ops.remote_root()?.is_some_and(|root| root.id != root_id) {
            return Ok(Err(Blocked::RootMismatch));
        }
        let mut tally = Tally::default();
        for item in &page.value {
            // Keep the Personal deletion path unreachable from this entry point.
            ops.forget_orphan(&item.id)?;
            ingest::apply_live(ops, rules, Mode::CatchUp, item, &mut tally)?;
        }
        Ok(Ok(tally))
    })?;
    outcome.map_err(Error::from)
}
