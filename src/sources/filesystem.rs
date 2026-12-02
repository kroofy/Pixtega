//! Filesystem Source adapter.
//!
//! Resolves keys beneath a configured absolute root. Rejects every symlink
//! encountered below the root. A missing regular file is absence; a
//! directory or other non-regular file is Source unavailability. Enforces
//! the same byte limit as the HTTP(S) adapter.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::FilesystemSourceConfig;
use crate::errors::{ConfigError, SourceError};
use crate::sources::{FetchLimits, Source};
use crate::types::{FetchedObject, IdentifiedObject, ObjectIdentity, UpstreamKey};

/// Read files in bounded chunks so the byte limit is enforced while
/// reading, independent of what metadata reported.
const READ_CHUNK_BYTES: usize = 64 * 1024;

pub struct FilesystemSource {
    /// Absolute, canonicalized root directory (validated by configuration).
    root: PathBuf,
    limits: FetchLimits,
}

impl FilesystemSource {
    pub fn new(config: &FilesystemSourceConfig, limits: FetchLimits) -> Result<Self, ConfigError> {
        Ok(FilesystemSource {
            root: config.root.clone(),
            limits,
        })
    }
}

#[async_trait]
impl Source for FilesystemSource {
    async fn fetch(&self, key: &UpstreamKey) -> Result<FetchedObject, SourceError> {
        let root = self.root.clone();
        let segments = key.segments().to_vec();
        let limits = self.limits;
        self.limits
            .within(run_cancellable(move |cancel| {
                fetch_blocking(&root, &segments, &limits, cancel)
            }))
            .await
    }

    async fn identify(&self, key: &UpstreamKey) -> Result<Option<IdentifiedObject>, SourceError> {
        let root = self.root.clone();
        let segments = key.segments().to_vec();
        let limits = self.limits;
        self.limits
            .within(run_cancellable(move |cancel| {
                identify_blocking(&root, &segments, &limits, cancel)
            }))
            .await
    }
}

/// Run blocking filesystem work and stop it when the caller gives up.
///
/// Dropping a `spawn_blocking` handle does not stop the closure: a read
/// abandoned by a timeout would keep filling its buffer after the request
/// released its derivation permit. The flag is raised when this future is
/// dropped or finishes, and the read loop checks it between chunks, so
/// abandoned work ends within one chunk.
async fn run_cancellable<T, F>(work: F) -> Result<T, SourceError>
where
    T: Send + 'static,
    F: FnOnce(&AtomicBool) -> Result<T, SourceError> + Send + 'static,
{
    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancel.clone());
    tokio::task::spawn_blocking(move || {
        // A request that timed out while this job was still queued must
        // not start the walk at all.
        if cancel.load(Ordering::Relaxed) {
            return Err(SourceError::Timeout);
        }
        work(&cancel)
    })
    .await
    .map_err(|_| unavailable("filesystem worker task failed"))?
}

fn unavailable(detail: &str) -> SourceError {
    SourceError::Unavailable {
        upstream_status: None,
        detail: detail.to_string(),
    }
}

fn io_unavailable(what: &str, err: &std::io::Error) -> SourceError {
    SourceError::Unavailable {
        upstream_status: None,
        detail: format!("{what} ({:?})", err.kind()),
    }
}

fn not_found() -> SourceError {
    SourceError::NotFound {
        upstream_status: None,
    }
}

/// The opened Source Object and the metadata of that same open file.
struct OpenedFile {
    file: File,
    metadata: std::fs::Metadata,
}

/// Walk `segments` beneath `root` component by component using
/// `symlink_metadata` so symlinks are detected, never followed, then open
/// the final component with `O_NOFOLLOW`.
///
/// Type, size, and identity come from `fstat` on the opened descriptor, not
/// from the path walk: a file or symlink swapped in after the walk is never
/// read under the walked file's identity. `O_NONBLOCK` keeps a FIFO
/// swapped in after the walk from blocking the open, and `O_NOCTTY` keeps
/// a tty from becoming the controlling terminal; both are then rejected as
/// non-regular.
fn open_file(
    root: &Path,
    segments: &[String],
    limits: &FetchLimits,
    cancel: &AtomicBool,
) -> Result<OpenedFile, SourceError> {
    // Checked before every filesystem call: a syscall already blocked
    // cannot be interrupted, but none starts after the caller gave up.
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) {
            Err(SourceError::Timeout)
        } else {
            Ok(())
        }
    };
    if segments.is_empty() {
        return Err(unavailable("empty upstream key"));
    }

    let mut path = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        // Each segment must be exactly one normal component, spelled as
        // given: `..`, `.`, an absolute segment, or a separator would leave
        // the root. `components()` normalizes `a/` and `a/.` to `a`, but a
        // trailing slash makes `lstat` follow a symlink, so the component
        // must equal the whole segment.
        let mut components = Path::new(segment).components();
        if !matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(name)), None) if name == segment.as_str()
        ) {
            return Err(unavailable("invalid path segment"));
        }
        path.push(segment);
        check_cancel()?;
        let step = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            // An intermediate component that is not a directory means the
            // key cannot name an object: absence, not a fault.
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(not_found())
            }
            Err(err) => return Err(io_unavailable("filesystem metadata read failed", &err)),
        };
        if step.file_type().is_symlink() {
            // Every symlink below the root is rejected, whether it points
            // inside or outside the root.
            return Err(unavailable("symlink in source path"));
        }
        // Never open a known non-regular final component: opening a device
        // can have side effects. `fstat` below stays the authority.
        if index + 1 == segments.len() && !step.is_file() {
            return Err(unavailable("source path is not a regular file"));
        }
    }

    check_cancel()?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&path)
    {
        Ok(file) => file,
        // Replaced between the walk and the open.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(not_found())
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(unavailable("symlink in source path"))
        }
        Err(err) => return Err(io_unavailable("filesystem open failed", &err)),
    };
    check_cancel()?;
    let metadata = file
        .metadata()
        .map_err(|err| io_unavailable("filesystem metadata read failed", &err))?;
    if !metadata.is_file() {
        return Err(unavailable("source path is not a regular file"));
    }
    limits.admit(metadata.len(), None)?;
    Ok(OpenedFile { file, metadata })
}

fn file_identity(segments: &[String], metadata: &std::fs::Metadata) -> Option<ObjectIdentity> {
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(ObjectIdentity::weak(format!(
        "{}:{}:{}",
        mtime,
        metadata.len(),
        segments.join("/")
    )))
}

fn fetch_blocking(
    root: &Path,
    segments: &[String],
    limits: &FetchLimits,
    cancel: &AtomicBool,
) -> Result<FetchedObject, SourceError> {
    let opened = open_file(root, segments, limits, cancel)?;
    let identity = file_identity(segments, &opened.metadata);
    let mut fetched = read_all_limited(opened.file, limits, opened.metadata.len(), cancel)?;
    fetched.identity = identity;
    Ok(fetched)
}

fn identify_blocking(
    root: &Path,
    segments: &[String],
    limits: &FetchLimits,
    cancel: &AtomicBool,
) -> Result<Option<IdentifiedObject>, SourceError> {
    let opened = open_file(root, segments, limits, cancel)?;
    Ok(
        file_identity(segments, &opened.metadata).map(|identity| IdentifiedObject {
            identity,
            upstream_status: None,
        }),
    )
}

/// The chunked read loop, enforcing the byte limit on the bytes actually
/// read (the size `fstat` reported may not match them). Split from the
/// open so the `Interrupted` retry, the streaming limit, and cancellation
/// can be exercised with an arbitrary reader.
fn read_all_limited(
    mut reader: impl Read,
    limits: &FetchLimits,
    size_hint: u64,
    cancel: &AtomicBool,
) -> Result<FetchedObject, SourceError> {
    let mut body = limits.body(Some(size_hint), None)?;
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(SourceError::Timeout);
        }
        let read = match reader.read(&mut chunk) {
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(io_unavailable("filesystem read failed", &err)),
        };
        if read == 0 {
            break;
        }
        body.push(&chunk[..read])?;
    }

    Ok(FetchedObject {
        bytes: body.into_bytes(),
        upstream_status: None,
        identity: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that yields scripted results, then EOF.
    struct ScriptedReader {
        script: Vec<Result<Vec<u8>, std::io::ErrorKind>>,
    }

    impl Read for ScriptedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.script.is_empty() {
                return Ok(0);
            }
            match self.script.remove(0) {
                Ok(data) => {
                    buf[..data.len()].copy_from_slice(&data);
                    Ok(data.len())
                }
                Err(kind) => Err(std::io::Error::from(kind)),
            }
        }
    }

    fn limits(max_bytes: u64) -> FetchLimits {
        FetchLimits {
            max_bytes,
            timeout: std::time::Duration::from_secs(1),
            max_redirects: 0,
        }
    }

    fn assert_unavailable(result: Result<FetchedObject, SourceError>, what: &str) {
        assert!(
            matches!(result, Err(SourceError::Unavailable { .. })),
            "{what}: expected Unavailable, got {result:?}"
        );
    }

    /// An `Interrupted` read is retried transparently; the data still
    /// arrives. Any other read error is unavailability, even when a retry
    /// would have produced data.
    #[test]
    fn interrupted_reads_are_retried_and_other_errors_are_unavailable() {
        let fetched = read_all_limited(
            ScriptedReader {
                script: vec![
                    Err(std::io::ErrorKind::Interrupted),
                    Ok(b"abc".to_vec()),
                    Err(std::io::ErrorKind::Interrupted),
                    Ok(b"def".to_vec()),
                ],
            },
            &limits(1024),
            0,
            &AtomicBool::new(false),
        )
        .expect("interrupted reads must be retried");
        assert_eq!(fetched.bytes, b"abcdef");

        assert_unavailable(
            read_all_limited(
                ScriptedReader {
                    script: vec![
                        Err(std::io::ErrorKind::PermissionDenied),
                        Ok(b"abc".to_vec()),
                    ],
                },
                &limits(1024),
                0,
                &AtomicBool::new(false),
            ),
            "non-Interrupted read error",
        );
    }

    /// The streaming limit is enforced on cumulative bytes: a first chunk
    /// alone may exceed it, and the boundary itself is accepted.
    #[test]
    fn streaming_byte_limit_is_cumulative_and_inclusive() {
        let over = read_all_limited(
            ScriptedReader {
                script: vec![Ok(b"12345".to_vec())],
            },
            &limits(4),
            0,
            &AtomicBool::new(false),
        );
        assert!(
            matches!(over, Err(SourceError::TooLarge { .. })),
            "5 bytes against a limit of 4 must be TooLarge, got {over:?}"
        );

        let exact = read_all_limited(
            ScriptedReader {
                script: vec![Ok(b"12".to_vec()), Ok(b"34".to_vec())],
            },
            &limits(4),
            0,
            &AtomicBool::new(false),
        )
        .expect("exactly max_bytes must be accepted");
        assert_eq!(exact.bytes, b"1234");
    }

    /// A raised cancel flag stops the read before the next chunk.
    #[test]
    fn cancelled_reads_stop_with_timeout() {
        let result = read_all_limited(
            ScriptedReader {
                script: vec![Ok(b"abc".to_vec())],
            },
            &limits(1024),
            0,
            &AtomicBool::new(true),
        );
        assert!(
            matches!(result, Err(SourceError::Timeout)),
            "cancelled read must be Timeout, got {result:?}"
        );
    }

    /// A raised cancel flag stops the walk before any filesystem call.
    #[test]
    fn cancelled_walks_stop_with_timeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("photo.jpg"), b"x").unwrap();
        let result = identify_blocking(
            dir.path(),
            &["photo.jpg".to_string()],
            &limits(1024),
            &AtomicBool::new(true),
        );
        assert!(
            matches!(result, Err(SourceError::Timeout)),
            "cancelled walk must be Timeout, got {result:?}"
        );
    }

    /// Segments that are not exactly one normal path component never leave
    /// the root, even when an `UpstreamKey` is built outside request
    /// parsing.
    #[test]
    fn segments_that_leave_the_root_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("inside.jpg"), b"x").unwrap();
        for segment in [
            "..",
            ".",
            "/etc/passwd",
            "a/b",
            "",
            "a/",
            "a/.",
            "a//",
            "a/./",
        ] {
            assert_unavailable(
                fetch_blocking(
                    &dir.path().join("sub"),
                    &[segment.to_string()],
                    &limits(1024),
                    &AtomicBool::new(false),
                ),
                segment,
            );
        }
    }

    /// A FIFO at the final component is rejected as non-regular without
    /// blocking the open.
    #[test]
    fn fifo_is_unavailable_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(status.success());
        assert_unavailable(
            fetch_blocking(
                dir.path(),
                &["pipe".to_string()],
                &limits(1024),
                &AtomicBool::new(false),
            ),
            "fifo",
        );
    }

    /// Metadata errors during the walk that are not NotFound (here an
    /// invalid path with an embedded NUL) are unavailability, not absence.
    #[test]
    fn metadata_errors_other_than_absence_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_unavailable(
            fetch_blocking(
                dir.path(),
                &["nul\0byte".to_string()],
                &limits(1024),
                &AtomicBool::new(false),
            ),
            "invalid path metadata error",
        );
    }
}
