// SPDX-License-Identifier: MIT

//! Shared testing utilities and report assertion helpers.

extern crate alloc;

use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use crate::{
    checker::{FsChecker, Severity, VerifyReport},
    filesystem::FsFilesystem,
    formatter::FsFormatter,
    injector::FsTreeInjector,
    resolver::{FileAttributes, FsNode},
    vfs::{
        AbortOutcome, FsDriver, FsVfs, FsVfsError, FsVfsResult, MutationState, VfsCapabilities,
        VfsStat,
    },
};
use rimio::{
    RimIO,
    prelude::{MemRimIO, SliceRimIO, VecRimIO},
};

pub struct ExpectedFile<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
}

pub struct ExpectedLink<'a> {
    pub path: &'a str,
    pub target: &'a str,
}

pub fn file<'a>(name: impl Into<String>, bytes: &'a [u8]) -> FsNode<'a> {
    file_with_attr(name, bytes, FileAttributes::new_file())
}

pub fn file_with_attr<'a>(
    name: impl Into<String>,
    bytes: &'a [u8],
    attr: FileAttributes,
) -> FsNode<'a> {
    FsNode::new_file_from_source(name, Box::new(VecRimIO::new(bytes.to_vec())), attr)
}

pub fn basic_tree<'a>() -> FsNode<'a> {
    FsNode::new_container(vec![
        file("hello.txt", b"Hello World!"),
        FsNode::new_dir("subdir"),
        file("subdir/nested.txt", b"Nested file content"),
        FsNode::new_symlink("link_to_hello", "hello.txt"),
    ])
}

pub fn nested_files_tree<'a>() -> FsNode<'a> {
    FsNode::Container {
        attr: FileAttributes::new_dir(),
        children: vec![
            FsNode::Dir {
                name: "subdir".to_string(),
                attr: FileAttributes::new_dir(),
                children: vec![FsNode::new_file("hello.txt", b"Hello World!".to_vec())],
            },
            FsNode::new_file("readme.md", b"Test Readme".to_vec()),
        ],
    }
}

pub fn assert_structural_tree_eq(expected: &mut FsNode<'_>, actual: &mut FsNode<'_>, name: &str) {
    expected.sort_children_recursively();
    actual.sort_children_recursively();

    assert!(
        expected.structural_eq(actual),
        "Tree structure mismatch for {name}\nExpected:\n{expected}\nActual:\n{actual}"
    );
}

pub fn assert_no_findings(report: &VerifyReport) {
    assert_eq!(report.findings.len(), 0, "{report:?}");
}

pub fn assert_no_errors(report: &VerifyReport) {
    assert!(!report.has_error(), "{report:?}");
}

pub fn assert_has_error(report: &VerifyReport, code: &str) {
    expect_error(report, code);
}

/// Find an error by stable diagnostic code, preserving the full report on failure.
pub fn expect_error<'a>(report: &'a VerifyReport, code: &str) -> &'a crate::checker::Finding {
    report
        .findings
        .iter()
        .find(|finding| finding.code == code && finding.sev == Severity::Error)
        .unwrap_or_else(|| panic!("expected error {code}, got {report:?}"))
}

pub fn assert_has_warning(report: &VerifyReport, code: &str) {
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == code && finding.sev == Severity::Warn),
        "expected warning {code}, got {report:?}"
    );
}

pub fn assert_exists<V: FsVfs>(vfs: &mut V, paths: &[&str]) {
    for path in paths {
        assert!(vfs.exists(path), "expected path to exist: {path}");
    }
}

pub fn assert_missing<V: FsVfs>(vfs: &mut V, paths: &[&str]) {
    for path in paths {
        assert!(!vfs.exists(path), "expected path to be missing: {path}");
    }
}

pub fn assert_dirs<V: FsVfs>(vfs: &mut V, paths: &[&str]) {
    for path in paths {
        let stat = vfs
            .stat(path)
            .unwrap_or_else(|err| panic!("failed to stat {path}: {err:?}"));
        assert!(stat.is_dir(), "expected directory: {path}");
    }
}

pub fn assert_files<V: FsVfs>(vfs: &mut V, files: &[ExpectedFile<'_>]) {
    for file in files {
        let bytes = vfs
            .read_file(file.path)
            .unwrap_or_else(|err| panic!("failed to read file {}: {err:?}", file.path));
        assert_eq!(bytes, file.bytes, "unexpected file content: {}", file.path);
    }
}

pub fn assert_symlinks<V: FsVfs>(vfs: &mut V, links: &[ExpectedLink<'_>]) {
    for link in links {
        let target = vfs
            .read_link(link.path)
            .unwrap_or_else(|err| panic!("failed to read link {}: {err:?}", link.path));
        assert_eq!(target, link.target, "unexpected link target: {}", link.path);
    }
}

pub fn assert_dir_entries<V: FsVfs>(vfs: &mut V, path: &str, expected: &[&str]) {
    let mut entries = vfs
        .read_dir(path)
        .unwrap_or_else(|err| panic!("failed to read directory {path}: {err:?}"));
    entries.sort();

    let mut expected: Vec<String> = expected.iter().map(|entry| entry.to_string()).collect();
    expected.sort();

    assert_eq!(entries, expected, "unexpected directory entries: {path}");
}

/// Deterministic, fail-before-operation I/O adapter for mutation tests.
/// The zero-based operation index counts reads, writes and flushes. A fault fires
/// once; subsequent I/O succeeds normally. This does not simulate torn writes or
/// durable storage. Offset and size queries delegate without consuming an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultOperation {
    Read { offset: u64, len: usize },
    Write { offset: u64, len: usize },
    Flush,
}

pub struct FaultRimIO<IO> {
    pub inner: IO,
    fail_at: Option<usize>,
    persistent: bool,
    partial_write_len: Option<usize>,
    pub operations: Vec<FaultOperation>,
    pub triggered: bool,
}

impl<IO> FaultRimIO<IO> {
    pub fn new(inner: IO, fail_at: Option<usize>) -> Self {
        Self {
            inner,
            fail_at,
            persistent: false,
            partial_write_len: None,
            operations: Vec::new(),
            triggered: false,
        }
    }

    pub fn with_persistent(mut self, persistent: bool) -> Self {
        self.persistent = persistent;
        self
    }

    pub fn with_partial_write(mut self, partial_len: usize) -> Self {
        self.partial_write_len = Some(partial_len);
        self
    }
}

impl<IO: rimio::RimRead> rimio::RimRead for FaultRimIO<IO> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
        let index = self.operations.len();
        self.operations.push(FaultOperation::Read {
            offset,
            len: buf.len(),
        });
        if self.fail_at == Some(index) || (self.persistent && self.triggered) {
            self.triggered = true;
            return Err(rimio::RimIOError::Other("Injected I/O failure"));
        }
        self.inner.read_at(offset, buf)
    }
    fn total_size(&mut self) -> rimio::RimIOResult<u64> {
        self.inner.total_size()
    }
}
impl<IO: rimio::RimWrite> rimio::RimWrite for FaultRimIO<IO> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> rimio::RimIOResult {
        let index = self.operations.len();
        self.operations.push(FaultOperation::Write {
            offset,
            len: data.len(),
        });
        if self.fail_at == Some(index) || (self.persistent && self.triggered) {
            self.triggered = true;
            if let Some(partial_len) = self.partial_write_len {
                let to_write = partial_len.min(data.len());
                if to_write > 0 {
                    let _ = self.inner.write_at(offset, &data[..to_write]);
                }
            }
            return Err(rimio::RimIOError::Other("Injected I/O failure"));
        }
        self.inner.write_at(offset, data)
    }
    fn flush(&mut self) -> rimio::RimIOResult {
        let index = self.operations.len();
        self.operations.push(FaultOperation::Flush);
        if self.fail_at == Some(index) || (self.persistent && self.triggered) {
            self.triggered = true;
            return Err(rimio::RimIOError::Other("Injected I/O failure"));
        }
        self.inner.flush()
    }
}
impl<IO: rimio::RimIO> rimio::RimIO for FaultRimIO<IO> {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.inner.set_offset(offset)
    }
    fn partition_offset(&self) -> u64 {
        self.inner.partition_offset()
    }
}

/// An I/O wrapper that injects failures at targeted offsets or conditions.
pub struct FailingRimIO<IO> {
    pub inner: IO,
    fail_read_offset: Option<u64>,
    fail_write_offset: Option<u64>,
    persistent: bool,
    pub triggered: bool,
}

impl<IO> FailingRimIO<IO> {
    pub fn new(inner: IO) -> Self {
        Self {
            inner,
            fail_read_offset: None,
            fail_write_offset: None,
            persistent: false,
            triggered: false,
        }
    }

    pub fn fail_read_at(mut self, offset: u64) -> Self {
        self.fail_read_offset = Some(offset);
        self
    }

    pub fn fail_write_at(mut self, offset: u64) -> Self {
        self.fail_write_offset = Some(offset);
        self
    }

    pub fn with_persistent(mut self, persistent: bool) -> Self {
        self.persistent = persistent;
        self
    }
}

impl<IO: rimio::RimRead> rimio::RimRead for FailingRimIO<IO> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
        if (self.persistent && self.triggered) || self.fail_read_offset == Some(offset) {
            self.triggered = true;
            return Err(rimio::RimIOError::Other("Simulated I/O read failure"));
        }
        self.inner.read_at(offset, buf)
    }

    fn total_size(&mut self) -> rimio::RimIOResult<u64> {
        self.inner.total_size()
    }
}

impl<IO: rimio::RimWrite> rimio::RimWrite for FailingRimIO<IO> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> rimio::RimIOResult {
        if (self.persistent && self.triggered) || self.fail_write_offset == Some(offset) {
            self.triggered = true;
            return Err(rimio::RimIOError::Other("Simulated I/O write failure"));
        }
        self.inner.write_at(offset, data)
    }

    fn flush(&mut self) -> rimio::RimIOResult {
        if self.persistent && self.triggered {
            return Err(rimio::RimIOError::Other("Simulated I/O flush failure"));
        }
        self.inner.flush()
    }
}

impl<IO: rimio::RimIO> rimio::RimIO for FailingRimIO<IO> {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.inner.set_offset(offset)
    }

    fn partition_offset(&self) -> u64 {
        self.inner.partition_offset()
    }
}

/// Declares feature capabilities of a filesystem engine for conformance testing.
#[derive(Debug, Clone, Copy)]
pub struct FsCapabilities {
    pub supports_symlinks: bool,
    pub supports_nested_dirs: bool,
    pub case_sensitive: bool,
    pub max_file_size: u64,
    /// Allocation or record boundary supplied by the fixture; None for unaligned formats.
    pub boundary_size: Option<usize>,
    /// Exact freshly formatted root listing, when the format specifies it.
    pub formatted_root_entries: Option<&'static [&'static str]>,
}

impl Default for FsCapabilities {
    fn default() -> Self {
        Self {
            supports_symlinks: false,
            supports_nested_dirs: true,
            case_sensitive: false,
            max_file_size: u64::MAX,
            boundary_size: None,
            formatted_root_entries: None,
        }
    }
}

fn boundary_cases(boundary: usize) -> [(&'static str, usize); 4] {
    assert!(boundary > 0, "fixture boundary must be nonzero");
    let last = boundary
        .checked_mul(2)
        .and_then(|n| n.checked_add(1))
        .expect("fixture boundary overflow");
    [
        ("below.bin", boundary - 1),
        ("exact.bin", boundary),
        ("above.bin", boundary + 1),
        ("twoplus.bin", last),
    ]
}

fn boundary_payload(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i % 251) as u8).collect()
}

/// Generates a standardized directory tree testing boundary file sizes and hierarchies.
pub fn compliance_tree<'a>(caps: &FsCapabilities) -> FsNode<'a> {
    let mut children = vec![file("empty.txt", b""), file("byte.bin", b"A")];

    // Common sector size; the engine geometry may differ.
    let sector_data: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
    children.push(FsNode::new_file("sector.bin", sector_data));

    // Common block size; the engine geometry may differ.
    let cluster_data: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    children.push(FsNode::new_file("cluster.bin", cluster_data));

    // Multi-cluster payload (16 KiB = 16384 bytes)
    let multi_data: Vec<u8> = (0..16384).map(|i| (i % 251) as u8).collect();
    children.push(FsNode::new_file("large.bin", multi_data));

    if let Some(boundary) = caps.boundary_size {
        for (name, size) in boundary_cases(boundary) {
            assert!(
                size as u64 <= caps.max_file_size,
                "fixture exceeds file size limit"
            );
            children.push(FsNode::new_file(name, boundary_payload(size)));
        }
    }

    if caps.supports_nested_dirs {
        children.push(FsNode::Dir {
            name: "sub1".to_string(),
            attr: FileAttributes::new_dir(),
            children: vec![FsNode::Dir {
                name: "sub2".to_string(),
                attr: FileAttributes::new_dir(),
                children: vec![file("nested.txt", b"deep payload")],
            }],
        });
    }

    if caps.supports_symlinks {
        children.push(FsNode::new_symlink("symlink_to_byte", "byte.bin"));
    }

    FsNode::Container {
        attr: FileAttributes::new_dir(),
        children,
    }
}

/// Checks the exact-read contract through the stream exposed by a resolver.
/// Reads backwards and across common sector/block boundaries to catch readers
/// that accidentally depend on a cursor or expose allocation padding as data.
fn assert_compliance_stream<V: FsVfs>(vfs: &mut V, path: &str, expected: &[u8], boundary: usize) {
    let mut stream = vfs.open_file(path).expect("open compliance file failed");
    let size = expected.len() as u64;
    assert_eq!(
        stream.total_size().expect("stream size failed"),
        size,
        "{path}"
    );
    let mut buf = [0u8; 37];
    for offset in [
        boundary.saturating_mul(2).saturating_sub(1),
        boundary.saturating_sub(1),
        1,
        0,
        expected.len().saturating_sub(1),
    ] {
        if offset < expected.len() {
            let len = buf.len().min(expected.len() - offset);
            stream
                .read_at(offset as u64, &mut buf[..len])
                .expect("partial read failed");
            assert_eq!(
                &buf[..len],
                &expected[offset..offset + len],
                "{path} at {offset}"
            );
        }
    }
    stream
        .read_at(size, &mut [])
        .expect("empty read at EOF failed");
    assert!(
        stream.read_at(size, &mut buf[..1]).is_err(),
        "{path}: read past EOF succeeded"
    );
    if size > 0 {
        assert!(
            stream.read_at(size - 1, &mut buf[..2]).is_err(),
            "{path}: read crossing EOF succeeded"
        );
    }
}

/// Validates that all items in the compliance tree were correctly injected and can be read back byte-for-byte.
pub fn assert_compliance_readback<V: FsVfs>(resolver: &mut V, caps: &FsCapabilities) {
    assert!(resolver.exists("/"), "root '/' must exist");

    // 1. Empty file
    assert!(resolver.exists("empty.txt"), "empty.txt must exist");
    let empty = resolver
        .read_file("empty.txt")
        .expect("read empty.txt failed");
    assert!(
        empty.is_empty(),
        "empty.txt must be 0 bytes, got {}",
        empty.len()
    );

    // 2. One-byte file
    assert!(resolver.exists("byte.bin"), "byte.bin must exist");
    let byte_data = resolver
        .read_file("byte.bin")
        .expect("read byte.bin failed");
    assert_eq!(byte_data, b"A", "byte.bin content mismatch");

    // 3. Sector boundary (512 bytes)
    let expected_sector: Vec<u8> = (0..512).map(|i| (i % 251) as u8).collect();
    let actual_sector = resolver
        .read_file("sector.bin")
        .expect("read sector.bin failed");
    assert_eq!(
        actual_sector, expected_sector,
        "sector.bin content mismatch"
    );

    // 4. Cluster boundary (4096 bytes)
    let expected_cluster: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    let actual_cluster = resolver
        .read_file("cluster.bin")
        .expect("read cluster.bin failed");
    assert_eq!(
        actual_cluster, expected_cluster,
        "cluster.bin content mismatch"
    );

    // 5. Multi-cluster (16 KiB)
    let expected_large: Vec<u8> = (0..16384).map(|i| (i % 251) as u8).collect();
    let actual_large = resolver
        .read_file("large.bin")
        .expect("read large.bin failed");
    assert_eq!(actual_large, expected_large, "large.bin content mismatch");

    for (path, expected) in [
        ("empty.txt", empty.as_slice()),
        ("byte.bin", byte_data.as_slice()),
        ("sector.bin", expected_sector.as_slice()),
        ("cluster.bin", expected_cluster.as_slice()),
        ("large.bin", expected_large.as_slice()),
    ] {
        assert!(resolver.is_file(path), "expected regular file: {path}");
        assert_compliance_stream(resolver, path, expected, caps.boundary_size.unwrap_or(4096));
    }
    if let Some(boundary) = caps.boundary_size {
        for (path, size) in boundary_cases(boundary) {
            let expected = boundary_payload(size);
            assert!(resolver.is_file(path), "expected regular file: {path}");
            assert_eq!(
                resolver.read_file(path).expect("boundary read failed"),
                expected,
                "{path}"
            );
            assert_compliance_stream(resolver, path, &expected, boundary);
        }
    }
    assert_eq!(
        resolver.exists("BYTE.BIN"),
        !caps.case_sensitive,
        "case lookup contract"
    );
    if !caps.case_sensitive {
        assert_eq!(resolver.read_file("BYTE.BIN").unwrap(), b"A");
    }
    let entries = resolver.read_dir("/").unwrap();
    assert!(
        entries.iter().any(|name| name == "byte.bin"),
        "listing must preserve names"
    );
    assert_dirs(resolver, &["/"]);
    assert_missing(resolver, &["missing-contract.bin"]);
    assert!(resolver.open_file("missing-contract.bin").is_err());

    // 6. Nested directories
    if caps.supports_nested_dirs {
        assert!(resolver.exists("sub1"), "sub1 must exist");
        assert!(resolver.exists("sub1/sub2"), "sub1/sub2 must exist");
        assert!(
            resolver.exists("sub1/sub2/nested.txt"),
            "nested.txt must exist"
        );
        assert_eq!(
            resolver.exists("SUB1/SUB2/NESTED.TXT"),
            !caps.case_sensitive
        );
        assert_eq!(
            resolver.read_file("/sub1/sub2/nested.txt").unwrap(),
            b"deep payload"
        );
        assert_dirs(resolver, &["sub1", "sub1/sub2"]);
        assert_dir_entries(resolver, "sub1", &["sub2"]);
        assert_dir_entries(resolver, "sub1/sub2", &["nested.txt"]);
        assert_missing(resolver, &["sub1/sub2/missing.txt"]);
        let nested = resolver
            .read_file("sub1/sub2/nested.txt")
            .expect("read nested.txt failed");
        assert_eq!(nested, b"deep payload", "nested.txt content mismatch");
    }

    // 7. Symlinks
    if caps.supports_symlinks {
        assert!(
            resolver.exists("symlink_to_byte"),
            "symlink_to_byte must exist"
        );
        let target = resolver
            .read_link("symlink_to_byte")
            .expect("read_link failed");
        assert_eq!(target, "byte.bin", "symlink target mismatch");
    }
}

/// Universal conformance test for any storage engine implementing `FsFilesystem`.
///
/// Validates:
/// 1. Formatter completes and flushes cleanly.
/// 2. Checker passes with 0 errors on virgin formatted filesystem.
/// 3. Root exists (native system entries are allowed).
/// 4. Fixed payloads and fixture boundary sizes B-1, B, B+1, 2B+1 inject cleanly.
/// 5. Checker passes with 0 errors post-injection.
/// 6. Resolver retrieves every payload byte-for-byte and verifies structural layout.
pub fn test_fs_contract_compliance<FS, M, IO>(io: &mut IO, meta: &M, caps: FsCapabilities)
where
    for<'a> FS: FsFilesystem<'a, Meta = M>,
    M: Clone,
    IO: RimIO,
{
    // Phase 1: Format
    {
        let mut fmt = FS::formatter(io, meta);
        fmt.format(false).expect("formatter failed");
        fmt.flush().expect("format flush failed");
    }

    // Phase 2: Post-format integrity check
    {
        let mut chk = FS::checker(io, meta);
        let rep = chk.check_all().expect("post-format checker failed");
        assert_no_errors(&rep);
        if caps.formatted_root_entries.is_some() {
            assert_no_findings(&rep);
        }
    }

    // Phase 3: Root invariant
    {
        let mut vfs = FS::vfs(io, meta);
        assert!(vfs.exists("/"), "root '/' must exist post-format");
        if let Some(entries) = caps.formatted_root_entries {
            assert_dir_entries(&mut vfs, "/", entries);
        }
    }

    // Phase 4: Inject compliance tree
    let mut tree = compliance_tree(&caps);
    {
        let mut inj = FS::injector(io, meta).expect("injector creation failed");
        inj.inject_tree(&mut tree).expect("injection failed");
        inj.flush().expect("flush failed");
    }

    // Phase 5: Post-injection integrity check
    {
        let mut chk = FS::checker(io, meta);
        let rep = chk.check_all().expect("post-injection checker failed");
        assert_no_errors(&rep);
    }

    // Phase 6: VFS readback verification
    {
        let mut vfs = FS::vfs(io, meta);
        assert_compliance_readback(&mut vfs, &caps);
    }
    if caps.supports_nested_dirs {
        assert_contract_transfer::<FS, M, IO>(io, meta);
    }
}

/// Corrupt a single byte at the specified offset by applying a mutation function.
/// Returns the original byte before mutation.
pub fn corrupt_byte_at(
    io: &mut (dyn RimIO + '_),
    offset: u64,
    mutate: impl FnOnce(u8) -> u8,
) -> u8 {
    let mut buf = [0u8; 1];
    io.read_at(offset, &mut buf)
        .expect("read before corrupt failed");
    let original = buf[0];
    buf[0] = mutate(original);
    io.write_at(offset, &buf)
        .expect("write corrupt byte failed");
    original
}

/// Corrupt bytes at the specified offset with invalid replacement bytes.
/// Returns the original bytes before mutation.
pub fn corrupt_bytes_at(io: &mut (dyn RimIO + '_), offset: u64, bad_bytes: &[u8]) -> Vec<u8> {
    let mut original = vec![0u8; bad_bytes.len()];
    io.read_at(offset, &mut original)
        .expect("read before corrupt failed");
    io.write_at(offset, bad_bytes)
        .expect("write corrupt bytes failed");
    original
}

/// A source that requires the streaming API and can fail during payload reads.
struct ContractSource {
    fail: bool,
    triggered: core::cell::Cell<bool>,
}

struct ContractStream<'a> {
    source: &'a ContractSource,
}

impl rimio::RimRead for ContractStream<'_> {
    fn total_size(&mut self) -> rimio::RimIOResult<u64> {
        Ok(8193)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
        if self.source.fail {
            self.source.triggered.set(true);
            return Err(rimio::RimIOError::Other("contract source read failure"));
        }
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > 8193)
        {
            return Err(rimio::RimIOError::OutOfBounds);
        }
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = ((offset + i as u64) % 251) as u8;
        }
        Ok(())
    }
}

impl FsVfs for ContractSource {
    fn identifier(&self) -> &'static str {
        "ContractSource"
    }
    fn capabilities(&self) -> VfsCapabilities {
        VfsCapabilities::read_only(true, false)
    }
    fn stat(&mut self, path: &str) -> FsVfsResult<VfsStat> {
        match path.trim_matches('/') {
            "" | "transfer" => Ok(VfsStat::new_dir(FileAttributes::new_dir())),
            "transfer/data.bin" => Ok(VfsStat::new_file(8193, FileAttributes::new_file())),
            _ => Err(FsVfsError::InvalidPath("unknown contract path")),
        }
    }
    fn read_dir(&mut self, path: &str) -> FsVfsResult<Vec<String>> {
        match path.trim_matches('/') {
            "" => Ok(vec!["transfer".to_string()]),
            "transfer" => Ok(vec!["data.bin".to_string()]),
            _ => Err(FsVfsError::InvalidPath("unknown contract directory")),
        }
    }
    fn open_file<'b>(&'b mut self, path: &str) -> FsVfsResult<Box<dyn rimio::RimRead + 'b>> {
        assert_eq!(path.trim_matches('/'), "transfer/data.bin");
        Ok(Box::new(ContractStream { source: self }))
    }
    fn read_file(&mut self, _: &str) -> FsVfsResult<Vec<u8>> {
        panic!("VFS transfer must use open_file, not materialize payloads")
    }
}

/// Exercises streaming transfer and source failure propagation on a fresh destination.
fn assert_contract_transfer<FS, M, IO>(io: &mut IO, meta: &M)
where
    for<'a> FS: FsFilesystem<'a, Meta = M>,
    M: Clone,
    IO: RimIO,
{
    let size = usize::try_from(io.total_size().unwrap()).expect("fixture too large");
    for fail in [false, true] {
        let mut destination = vec![0; size];
        let mut destination_io = rimio::MemRimIO::new(&mut destination);
        let io = &mut destination_io;
        {
            let mut formatter = FS::formatter(io, meta);
            formatter.format(false).unwrap();
            formatter.flush().unwrap();
        }
        let mut source = ContractSource {
            fail,
            triggered: core::cell::Cell::new(false),
        };
        {
            let mut injector = FS::injector(io, meta).unwrap();
            let result = injector.inject_tree_from_vfs(&mut source, "/*");
            if fail {
                assert!(
                    source.triggered.get(),
                    "failure must occur during a payload read"
                );
                let error = result.expect_err("source read failure was swallowed");
                let mut cause = error.source();
                let mut propagated = false;
                while let Some(current) = cause {
                    if current
                        == crate::errors::FsError::IO(rimio::RimIOError::Other(
                            "contract source read failure",
                        ))
                    {
                        propagated = true;
                        break;
                    }
                    cause = current.source();
                }
                assert!(propagated, "source error was replaced: {error:?}");
            } else {
                let counts = result.expect("streaming transfer failed");
                assert_eq!(counts.files, 1);
                assert_eq!(counts.dirs, 1);
                assert_eq!(counts.bytes, 8193);
            }
        }
        if !fail {
            let mut vfs = FS::vfs(io, meta);
            assert_dir_entries(&mut vfs, "transfer", &["data.bin"]);
            assert_dirs(&mut vfs, &["transfer"]);
            let expected = boundary_payload(8193);
            assert_eq!(vfs.read_file("transfer/data.bin").unwrap(), expected);
            drop(vfs);
            assert_no_errors(&FS::checker(io, meta).check_all().unwrap());
        }
        // No rollback or clean-checker guarantee is assumed after failed mutation.
    }
}

/// I/O adapter that fails on the Nth write call (0-based), leaving reads intact.
struct WriteFaultIO<IO> {
    inner: IO,
    writes_remaining: usize,
}

impl<IO> WriteFaultIO<IO> {
    fn new(inner: IO, allow_writes: usize) -> Self {
        Self {
            inner,
            writes_remaining: allow_writes,
        }
    }
}

impl<IO: rimio::RimRead> rimio::RimRead for WriteFaultIO<IO> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> rimio::RimIOResult {
        self.inner.read_at(offset, buf)
    }

    fn total_size(&mut self) -> rimio::RimIOResult<u64> {
        self.inner.total_size()
    }
}

impl<IO: rimio::RimWrite> rimio::RimWrite for WriteFaultIO<IO> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> rimio::RimIOResult {
        if self.writes_remaining == 0 {
            return Err(rimio::RimIOError::Other("injected write fault"));
        }
        self.writes_remaining -= 1;
        self.inner.write_at(offset, data)
    }

    fn flush(&mut self) -> rimio::RimIOResult {
        self.inner.flush()
    }
}

impl<IO: rimio::RimIO> rimio::RimIO for WriteFaultIO<IO> {
    fn set_offset(&mut self, offset: u64) -> u64 {
        self.inner.set_offset(offset)
    }

    fn partition_offset(&self) -> u64 {
        self.inner.partition_offset()
    }
}

/// Universal conformance contract for any mutable filesystem implementing `FsDriver` + `FsVfsMut`.
///
/// Takes a freshly formatted disk image buffer and validates:
/// 1. Interactive CRUD (`create_dir`, `write_file`, `stat`, streaming `open_file`).
/// 2. `read_dir_entries` parity with `read_dir` + `stat`.
/// 3. Overwrite semantics (`overwrite = false` -> `AlreadyExists`, `overwrite = true` -> clean replace).
/// 4. `rename` (same-dir, cross-dir, case-only on case-insensitive engines).
/// 5. `remove` (file, empty dir, `DirectoryNotEmpty` on non-empty dir).
/// 6. Batch lifecycle (`begin_batch`, read rejection, clean `abort_batch`, `commit_batch`,
///    and dirty `abort_batch` -> `Poisoned`).
/// 7. Mid-mutation write fault injection -> `Poisoned` and fail-closed refusal.
/// 8. Strict read-only `FsDriver::check()` integrity after all normal mutations.
pub fn test_vfs_mut_contract_compliance(driver: &dyn FsDriver, formatted_disk: &[u8]) {
    // Phase 1: Full interactive CRUD + batch commit + read-only checker
    let mut disk = formatted_disk.to_vec();
    {
        let mut vfs = driver
            .open_mut(Box::new(MemRimIO::new(&mut disk)), None)
            .expect("open_mut failed on freshly formatted disk");
        let caps = vfs.capabilities();
        assert!(caps.can_read && caps.can_write);
        assert_eq!(vfs.mutation_state(), MutationState::Ready);

        // Create directories & files (small + multi-block)
        vfs.create_dir("/docs", &FileAttributes::new_dir())
            .expect("create_dir /docs failed");
        vfs.create_dir("/extra", &FileAttributes::new_dir())
            .expect("create_dir /extra failed");

        let mut small = SliceRimIO::new(b"hello vfs contract");
        vfs.write_file(
            "/readme.txt",
            &mut small,
            18,
            &FileAttributes::new_file(),
            false,
        )
        .expect("write_file /readme.txt failed");

        let large_payload: Vec<u8> = (0..8192).map(|i| ((i * 37) % 251) as u8).collect();
        let mut large = SliceRimIO::new(&large_payload);
        vfs.write_file(
            "/docs/large.bin",
            &mut large,
            large_payload.len() as u64,
            &FileAttributes::new_file(),
            false,
        )
        .expect("write_file /docs/large.bin failed");

        let mut note = SliceRimIO::new(b"contract note");
        vfs.write_file(
            "/extra/note.txt",
            &mut note,
            13,
            &FileAttributes::new_file(),
            false,
        )
        .expect("write_file /extra/note.txt failed");

        // Streaming read verification via open_file()
        {
            let mut stream = vfs.open_file("/docs/large.bin").expect("open_file failed");
            assert_eq!(stream.total_size().unwrap(), large_payload.len() as u64);
            let mut slice = [0u8; 257];
            stream.read_at(4000, &mut slice).unwrap();
            assert_eq!(&slice, &large_payload[4000..4257]);
        }

        // Parity between read_dir_entries() and read_dir() + stat()
        let dir_entries = vfs
            .read_dir_entries("/docs")
            .expect("read_dir_entries /docs failed");
        let names = vfs.read_dir("/docs").expect("read_dir /docs failed");
        assert_eq!(dir_entries.len(), names.len());
        for entry in &dir_entries {
            let st = vfs
                .stat(&alloc::format!("/docs/{}", entry.name))
                .expect("stat parity failed");
            assert_eq!(entry.stat.size, st.size, "size mismatch for {}", entry.name);
            assert_eq!(
                entry.stat.is_dir(),
                st.is_dir(),
                "kind mismatch for {}",
                entry.name
            );
        }

        // Duplicate without overwrite must fail with AlreadyExists
        let mut dup = SliceRimIO::new(b"dup");
        assert_eq!(
            vfs.write_file(
                "/readme.txt",
                &mut dup,
                3,
                &FileAttributes::new_file(),
                false,
            ),
            Err(FsVfsError::AlreadyExists)
        );

        // Safe overwrite/replace (small -> multi-block)
        if caps.can_replace {
            let updated_payload: Vec<u8> = (0..6000).map(|i| ((i * 13) % 251) as u8).collect();
            let mut updated = SliceRimIO::new(&updated_payload);
            vfs.write_file(
                "/readme.txt",
                &mut updated,
                updated_payload.len() as u64,
                &FileAttributes::new_file(),
                true,
            )
            .expect("overwrite /readme.txt failed");
            assert_eq!(vfs.read_file("/readme.txt").unwrap(), updated_payload);
        }

        // Rename: case-only (on case-insensitive FS) + cross-dir file + cross-dir directory
        if caps.can_rename {
            if !caps.case_sensitive {
                vfs.rename("/readme.txt", "/README.TXT")
                    .expect("case-only rename failed");
                assert!(vfs.try_exists("/README.TXT").unwrap());
            } else {
                vfs.rename("/readme.txt", "/readme_renamed.txt")
                    .expect("same-dir rename failed");
                assert!(vfs.try_exists("/readme_renamed.txt").unwrap());
                assert!(!vfs.try_exists("/readme.txt").unwrap());
            }

            vfs.rename("/extra/note.txt", "/docs/moved.txt")
                .expect("cross-dir file rename failed");
            assert_eq!(vfs.read_file("/docs/moved.txt").unwrap(), b"contract note");
            assert_eq!(vfs.stat("/extra/note.txt"), Err(FsVfsError::NotFound));

            vfs.create_dir("/extra/sub", &FileAttributes::new_dir())
                .expect("create_dir /extra/sub failed");
            vfs.rename("/extra/sub", "/docs/sub_moved")
                .expect("cross-dir dir rename failed");
            assert!(vfs.stat("/docs/sub_moved").unwrap().is_dir());
        }

        // Remove: non-empty dir fails with DirectoryNotEmpty, then empty dir & files succeed
        if caps.can_delete {
            assert_eq!(vfs.remove("/docs"), Err(FsVfsError::DirectoryNotEmpty));
            vfs.remove("/extra")
                .expect("remove empty dir /extra failed");
            assert_eq!(vfs.stat("/extra"), Err(FsVfsError::NotFound));
            if caps.can_rename {
                vfs.remove("/docs/moved.txt")
                    .expect("remove /docs/moved.txt failed");
                vfs.remove("/docs/sub_moved")
                    .expect("remove /docs/sub_moved failed");
                assert_eq!(vfs.stat("/docs/moved.txt"), Err(FsVfsError::NotFound));
            }
        }

        // Batch lifecycle: clean abort -> Ready, then commit -> Ready
        vfs.begin_batch().expect("begin_batch failed");
        assert_eq!(vfs.mutation_state(), MutationState::BatchActive);
        assert!(matches!(vfs.stat("/"), Err(FsVfsError::InvalidState(_))));
        assert_eq!(
            vfs.abort_batch().expect("clean abort failed"),
            AbortOutcome::Clean
        );
        assert_eq!(vfs.mutation_state(), MutationState::Ready);

        vfs.begin_batch().expect("second begin_batch failed");
        let mut batched = SliceRimIO::new(b"batched payload");
        vfs.write_file(
            "/docs/batch.txt",
            &mut batched,
            15,
            &FileAttributes::new_file(),
            false,
        )
        .expect("write_file in batch failed");
        vfs.commit_batch().expect("commit_batch failed");
        assert_eq!(vfs.mutation_state(), MutationState::Ready);
        assert_eq!(
            vfs.read_file("/docs/batch.txt").unwrap(),
            b"batched payload"
        );
    }

    // Read-only integrity check after all mutations
    let report = driver
        .check(&mut SliceRimIO::new(&disk), None)
        .expect("post-mutation driver.check() failed");
    assert_no_errors(&report);

    // Phase 2: Dirty batch abort must transition to Poisoned
    {
        let mut dirty_disk = formatted_disk.to_vec();
        let mut vfs = driver
            .open_mut(Box::new(MemRimIO::new(&mut dirty_disk)), None)
            .expect("open_mut for dirty batch test failed");
        vfs.begin_batch().unwrap();
        vfs.create_dir("/partial_batch", &FileAttributes::new_dir())
            .unwrap();
        assert_eq!(vfs.abort_batch().unwrap(), AbortOutcome::Poisoned);
        assert!(vfs.is_poisoned());
        assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
        assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
    }

    // Phase 3: Mid-mutation write fault injection must poison the session
    {
        let mut fault_disk = formatted_disk.to_vec();
        let fault_io = WriteFaultIO::new(MemRimIO::new(&mut fault_disk), 1);
        let mut vfs = driver
            .open_mut(Box::new(fault_io), None)
            .expect("open_mut with WriteFaultIO failed");
        let mut payload = SliceRimIO::new(b"faulted payload");
        let res = vfs.write_file(
            "/faulted.bin",
            &mut payload,
            15,
            &FileAttributes::new_file(),
            false,
        );
        assert!(
            matches!(res, Err(FsVfsError::IO(_))),
            "expected IO error on write fault, got {res:?}"
        );
        assert!(vfs.is_poisoned());
        assert_eq!(vfs.mutation_state(), MutationState::Poisoned);
        assert_eq!(vfs.stat("/"), Err(FsVfsError::Poisoned));
    }
}
