//! Bounded, content-typed recursive selection shared by TRUEOSFS and its ABI.
use crate::{ContentTypeId, DirEntry, NodeKind};
use alloc::{format, string::String, vec, vec::Vec};
use core::future::Future;

pub use v::vselection::{
    DEFAULT_DEPTH, ENTRY_CAP, FileSelection, MAX_DEPTH, decode, encode, valid_query,
};
use v::vselection::valid_relative;
const DIRECTORY_CAP: usize = 4096;

#[derive(Debug, Eq, PartialEq)]
pub enum SelectionError<E> {
    InvalidQuery,
    InvalidListing,
    Io(E),
}

/// Depth zero includes only immediate files; depth eight includes files under
/// eight child folders. The caller provides mounted-root-confined directory
/// listing and optional signature probing for old BLOB records. Stored types
/// remain authoritative; probing never retags files or trusts their suffixes.
/// Any I/O failure aborts the selection instead of returning a partial success.
pub async fn select_files<E, L, LF, P, PF>(
    content_type: ContentTypeId,
    max_depth: u8,
    mut list: L,
    mut probe: P,
) -> Result<FileSelection, SelectionError<E>>
where
    L: FnMut(String) -> LF,
    LF: Future<Output = Result<(Vec<DirEntry>, bool), E>>,
    P: FnMut(String) -> PF,
    PF: Future<Output = Result<Option<ContentTypeId>, E>>,
{
    if !valid_query(content_type, max_depth) {
        return Err(SelectionError::InvalidQuery);
    }
    let mut result = FileSelection::default();
    let mut pending = vec![(String::new(), 0u8)];
    let mut admitted_dirs = 1;
    while let Some((dir, depth)) = pending.pop() {
        let (mut entries, truncated) = list(dir.clone()).await.map_err(SelectionError::Io)?;
        result.truncated |= truncated;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            if !valid_relative(&entry.name) || entry.name.contains('/') {
                return Err(SelectionError::InvalidListing);
            }
            let path = if dir.is_empty() {
                entry.name
            } else {
                format!("{dir}/{}", entry.name)
            };
            if entry.kind == NodeKind::Directory {
                if depth == max_depth {
                    result.depth_limited = true;
                } else if admitted_dirs == DIRECTORY_CAP {
                    result.truncated = true;
                } else {
                    admitted_dirs += 1;
                    pending.push((path, depth + 1));
                }
                continue;
            }
            let selected = entry.content_type == content_type
                || (entry.content_type == ContentTypeId::BLOB
                    && content_type != ContentTypeId::BLOB
                    && probe(path.clone()).await.map_err(SelectionError::Io)?
                        == Some(content_type));
            if selected {
                if result.files.len() == ENTRY_CAP {
                    result.truncated = true;
                    continue;
                }
                result.files.push(path);
            }
        }
    }
    result.files.sort();
    result.files.dedup();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::{
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use std::{cell::RefCell, collections::BTreeMap};

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("test callbacks are immediately ready"),
        }
    }
    fn file(name: &str, ty: ContentTypeId) -> DirEntry {
        DirEntry {
            name: name.into(),
            kind: NodeKind::File,
            content_type: ty,
        }
    }
    fn dir(name: &str) -> DirEntry {
        DirEntry {
            name: name.into(),
            kind: NodeKind::Directory,
            content_type: ContentTypeId::NONE,
        }
    }

    #[test]
    fn typed_selection_ignores_suffixes_probes_only_blobs_and_obeys_depth() {
        let archive_type = ContentTypeId::ZIP;
        let tree = BTreeMap::from([
            (
                "",
                vec![
                    file("renamed.data", archive_type),
                    file("fake.zip", ContentTypeId::PNG),
                    file("old.zip", ContentTypeId::BLOB),
                    file("bad.zip", ContentTypeId::BLOB),
                    dir("sub"),
                ],
            ),
            ("sub", vec![file("nested.zip", archive_type), dir("deep")]),
            ("sub/deep", vec![file("last.zip", archive_type)]),
        ]);
        let probes = RefCell::new(Vec::new());
        let select = |depth| {
            run(select_files(
                archive_type,
                depth,
                |path| core::future::ready(Ok::<_, ()>((tree[path.as_str()].clone(), false))),
                |path| {
                    probes.borrow_mut().push(path.clone());
                    core::future::ready(Ok(if path == "old.zip" { Some(archive_type) } else { None }))
                },
            ))
            .unwrap()
        };
        let shallow = select(0);
        assert_eq!(shallow.files, vec!["old.zip", "renamed.data"]);
        assert!(shallow.depth_limited);
        assert!(!shallow.truncated);
        let one = select(1);
        assert_eq!(one.files, vec!["old.zip", "renamed.data", "sub/nested.zip"]);
        assert!(one.depth_limited);
        let all = select(8);
        assert_eq!(
            all.files,
            vec![
                "old.zip",
                "renamed.data",
                "sub/deep/last.zip",
                "sub/nested.zip"
            ]
        );
        assert!(!all.depth_limited);
        assert!(
            probes
                .borrow()
                .iter()
                .all(|p| p == "old.zip" || p == "bad.zip")
        );
        assert_eq!(decode(&encode(&all).unwrap()), Some(all));
    }

    #[test]
    fn limits_and_errors_are_not_silent() {
        let archive_type = ContentTypeId::ZIP;
        assert!(!valid_query(ContentTypeId::NONE, 8));
        assert!(!valid_query(ContentTypeId::from_raw(u32::MAX), 8));
        assert!(!valid_query(archive_type, 65));
        let listing = (0..ENTRY_CAP + 1)
            .map(|i| file(&format!("{i}"), archive_type))
            .collect::<Vec<_>>();
        let result = run(select_files(
            archive_type,
            0,
            |_| core::future::ready(Ok::<_, i32>((listing.clone(), false))),
            |_| core::future::ready(Ok(None)),
        ))
        .unwrap();
        assert!(result.truncated);
        assert_eq!(result.files.len(), ENTRY_CAP);
        let error = run(select_files(
            archive_type,
            8,
            |_| core::future::ready(Err::<(Vec<DirEntry>, bool), _>(-42)),
            |_| core::future::ready(Ok(None)),
        ));
        assert_eq!(error, Err(SelectionError::Io(-42)));
        let invalid = run(select_files(
            archive_type,
            8,
            |_| core::future::ready(Ok::<_, ()>((vec![dir("..")], false))),
            |_| core::future::ready(Ok(None)),
        ));
        assert_eq!(invalid, Err(SelectionError::InvalidListing));
        let truncated = run(select_files(
            archive_type,
            0,
            |_| core::future::ready(Ok::<_, ()>((Vec::new(), true))),
            |_| core::future::ready(Ok(None)),
        ))
        .unwrap();
        assert!(truncated.truncated);
    }

    #[test]
    fn depth_eight_includes_eight_subfolders_but_not_nine() {
        let archive_type = ContentTypeId::ZIP;
        let result = run(select_files(
            archive_type,
            8,
            |path| {
                let depth = if path.is_empty() {
                    0
                } else {
                    path.split('/').count()
                };
                core::future::ready(Ok::<_, ()>((
                    if depth < 10 {
                        vec![file("archive.zip", archive_type), dir("child")]
                    } else {
                        vec![file("archive.zip", archive_type)]
                    },
                    false,
                )))
            },
            |_| core::future::ready(Ok(None)),
        ))
        .unwrap();
        assert_eq!(result.files.len(), 9);
        assert!(result.depth_limited);
        assert!(!result.truncated);
        assert_eq!(
            result
                .files
                .iter()
                .map(|path| path.matches('/').count())
                .max(),
            Some(8)
        );
    }

    #[test]
    fn wire_rejects_traversal_and_malformed_results() {
        let sample = FileSelection {
            files: vec!["a/b.zip".into()],
            depth_limited: true,
            truncated: true,
        };
        let wire = encode(&sample).unwrap();
        assert_eq!(decode(&wire), Some(sample));
        for len in 0..wire.len() {
            assert!(decode(&wire[..len]).is_none());
        }
        let mut extra = wire.clone();
        extra.push(0);
        assert!(decode(&extra).is_none());
        for path in ["../bad", "/absolute", "a//b", "a/./b", "a\\b", "a\0b"] {
            assert!(
                encode(&FileSelection {
                    files: vec![path.into()],
                    ..Default::default()
                })
                .is_none()
            );
        }
    }
}
