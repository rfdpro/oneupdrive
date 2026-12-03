use std::io::{Error as IoError, ErrorKind};

use windows::Win32::Foundation::STATUS_CLOUD_FILE_UNSUCCESSFUL;

use super::*;

/// One `FETCH_PLACEHOLDERS` request for the immediate children of a directory.
/// Windows binds transfers to the directory through the callback keys.
pub struct FetchPlaceholders {
    key: CF_CONNECTION_KEY,
    transfer_key: i64,
    request_key: i64,
    cv: Option<CORRELATION_VECTOR>,
    /// The directory's placeholder identity. Empty for the registered root.
    pub identity: Vec<u8>,
    /// The sync root identity supplied at registration.
    pub sync_root_identity: Vec<u8>,
    /// The directory's path within the volume, as in [`Fetch::path`].
    pub path: String,
    /// The volume serial number and volume-local file IDs reported by Cloud Files.
    pub volume_serial_number: u32,
    pub file_id: i64,
    pub sync_root_file_id: i64,
    transferred: u64,
    done: bool,
}

impl FetchPlaceholders {
    /// Whether the requested directory is the registered root itself.
    pub fn is_root(&self) -> bool {
        self.file_id == self.sync_root_file_id
    }

    /// Supplies a batch of direct children. Child directories remain lazy.
    /// Use a `total` greater than the cumulative count for a non-final batch.
    /// On the final batch `total` must equal the cumulative count, including
    /// this batch. A directory with no entries takes `transfer(&[], 0, true)`.
    ///
    /// A successful final batch marks the directory fully populated. A
    /// Windows transfer failure ends the request, and any children already
    /// created remain in place. Existing files and placeholders are never
    /// superseded.
    pub fn transfer(&mut self, items: &[NewPlaceholder<'_>], total: u64, last: bool) -> Result<()> {
        if self.done {
            return Err(invalid_request("placeholder population request already ended"));
        }
        let count = u32::try_from(items.len()).map_err(|_| invalid_request("placeholder batch too large"))?;
        let total_count = i64::try_from(total).map_err(|_| invalid_request("placeholder total too large"))?;
        let cumulative = self.transferred + u64::from(count);
        if (last && total != cumulative) || (!last && (count == 0 || total <= cumulative)) {
            return Err(invalid_request("placeholder total does not match batch"));
        }
        if items.iter().any(|item| !is_child_name(item.name)) {
            return Err(invalid_request("expected a single child name"));
        }
        if items.iter().any(|item| {
            item.identity.len() > CF_PLACEHOLDER_MAX_FILE_IDENTITY_LENGTH as usize
                || (!item.folder && item.identity.is_empty())
        }) {
            return Err(invalid_request("invalid placeholder identity length"));
        }

        let result = self.transfer_batch(items, total_count, last);
        if result.is_err() {
            self.end_failed(STATUS_CLOUD_FILE_UNSUCCESSFUL);
        } else {
            self.transferred = cumulative;
            self.done = last;
        }
        result
    }

    fn transfer_batch(&self, items: &[NewPlaceholder<'_>], total: i64, last: bool) -> Result<()> {
        if !items.is_empty() {
            // A name collision can be reported in the entry's HRESULT even
            // when Windows accepts the operation. Finish separately so a
            // collision can't mark an incomplete directory fully populated.
            let announced_total = if last {
                total.checked_add(1).ok_or_else(|| invalid_request("placeholder total too large"))?
            } else {
                total
            };
            let (mut infos, _names) = create_infos(items, false);
            let processed = self.execute(
                CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_STOP_ON_ERROR,
                NTSTATUS(0),
                announced_total,
                &mut infos,
            )?;
            for info in &infos {
                win("CfExecute(TRANSFER_PLACEHOLDERS) entry", info.Result.ok())?;
            }
            if processed as usize != infos.len() {
                return Err(IoError::new(ErrorKind::InvalidData, "incomplete placeholder transfer").into());
            }
        }
        if last {
            self.execute(
                CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_DISABLE_ON_DEMAND_POPULATION,
                NTSTATUS(0),
                total,
                &mut [],
            )?;
        }
        Ok(())
    }

    /// Refuses enumeration with a cloud file NTSTATUS, such as [`NOT_IN_SYNC`].
    pub fn fail(mut self, status: i32) {
        self.end_failed(if status < 0 { NTSTATUS(status) } else { STATUS_CLOUD_FILE_UNSUCCESSFUL });
    }

    fn end_failed(&mut self, status: NTSTATUS) {
        if !self.done {
            let _ = self.execute(CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAG_NONE, status, 0, &mut []);
            self.done = true;
        }
    }

    fn execute(
        &self,
        flags: CF_OPERATION_TRANSFER_PLACEHOLDERS_FLAGS,
        status: NTSTATUS,
        total: i64,
        infos: &mut [CF_PLACEHOLDER_CREATE_INFO],
    ) -> Result<u32> {
        let count = u32::try_from(infos.len()).map_err(|_| invalid_request("placeholder batch too large"))?;
        let op = CF_OPERATION_INFO {
            StructSize: size_of::<CF_OPERATION_INFO>() as u32,
            Type: CF_OPERATION_TYPE_TRANSFER_PLACEHOLDERS,
            ConnectionKey: self.key,
            TransferKey: self.transfer_key,
            CorrelationVector: self.cv.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
            SyncStatus: std::ptr::null(),
            RequestKey: self.request_key,
        };
        let mut params = CF_OPERATION_PARAMETERS {
            ParamSize: (std::mem::offset_of!(CF_OPERATION_PARAMETERS, Anonymous)
                + size_of::<CF_OPERATION_PARAMETERS_0_4>()) as u32,
            Anonymous: CF_OPERATION_PARAMETERS_0 {
                TransferPlaceholders: CF_OPERATION_PARAMETERS_0_4 {
                    Flags: flags,
                    CompletionStatus: status,
                    PlaceholderTotalCount: total,
                    PlaceholderArray: if infos.is_empty() { std::ptr::null_mut() } else { infos.as_mut_ptr() },
                    PlaceholderCount: count,
                    EntriesProcessed: 0,
                },
            },
        };
        // SAFETY: the operation references only live buffers. The transfer
        // array is writable and holds exactly `count` entries. CfExecute
        // synchronously reads the names and identities in those entries.
        let result = unsafe { CfExecute(&op, &mut params) };
        win("CfExecute(TRANSFER_PLACEHOLDERS)", result)?;
        // SAFETY: TransferPlaceholders was initialized for this operation.
        Ok(unsafe { params.Anonymous.TransferPlaceholders.EntriesProcessed })
    }
}

impl Drop for FetchPlaceholders {
    fn drop(&mut self) {
        self.end_failed(STATUS_CLOUD_FILE_UNSUCCESSFUL);
    }
}

fn is_child_name(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c < ' ' || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
}

fn invalid_request(message: &'static str) -> Error {
    IoError::new(ErrorKind::InvalidInput, message).into()
}

pub(super) unsafe extern "system" fn on_fetch_placeholders(
    info: *const CF_CALLBACK_INFO,
    _params: *const CF_CALLBACK_PARAMETERS,
) {
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: Windows supplies valid callback info and field buffers
        // until this function returns. The connection owns the context.
        let (info, identity, sync_root_identity, cv, provider) = unsafe {
            let info = &*info;
            (
                info,
                copy_identity(info.FileIdentity, info.FileIdentityLength),
                copy_identity(info.SyncRootIdentity, info.SyncRootIdentityLength),
                info.CorrelationVector.as_ref().copied(),
                provider_of(info),
            )
        };
        let request = FetchPlaceholders {
            key: info.ConnectionKey,
            transfer_key: info.TransferKey,
            request_key: info.RequestKey,
            cv,
            identity,
            sync_root_identity,
            path: pcwstr(info.NormalizedPath),
            volume_serial_number: info.VolumeSerialNumber,
            file_id: info.FileId,
            sync_root_file_id: info.SyncRootFileId,
            transferred: 0,
            done: false,
        };
        if let Some(provider) = provider {
            provider.fetch_placeholders(request);
        }
    });
}

/// SAFETY: A non-null `identity` must point to `len` readable bytes.
unsafe fn copy_identity(identity: *const c_void, len: u32) -> Vec<u8> {
    if identity.is_null() {
        Vec::new()
    } else {
        // SAFETY: the caller guarantees the buffer is readable.
        unsafe { std::slice::from_raw_parts(identity.cast::<u8>(), len as usize) }.to_vec()
    }
}
