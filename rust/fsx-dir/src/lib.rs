//! Physical directory traversal for Linux and Android. The caller controls
//! work scheduling, per-block accounting, name matching and output order.
//! Adapted from find2fd's Rust traversal; see NOTICE.
#![cfg(any(target_os = "linux", target_os = "android"))]

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;

mod task;
pub use task::{Action, Handles, Task};

pub type Failure = &'static str;

/// Soft process descriptor limit, or zero if the limit cannot be queried.
pub fn descriptor_limit() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes to the provided rlimit on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0 {
        limit.rlim_cur as usize
    } else {
        0
    }
}

/// Keep the common leaf directory allocation-free. Only parents with pending
/// descendants need a shared descriptor after their records have been read.
pub struct Directory {
    local: Option<File>,
    shared: Option<Arc<File>>,
}

impl Directory {
    /// Resolve a root by path or a single child beneath an open parent.
    /// Never follow a symlink in the final component.
    pub fn open(parent: Option<&File>, name: &[u8]) -> Result<Self, Failure> {
        if parent.is_some() && (name.contains(&b'/') || matches!(name, b"." | b"..")) {
            return Err("invalid child component");
        }
        let parent = parent.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
        let name = CString::new(name).map_err(|_| "NUL directory path")?;
        // SAFETY: the C string and parent remain live through openat. No O_CREAT.
        let descriptor = unsafe {
            libc::openat(
                parent,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if descriptor < 0 {
            return Err("physical directory anchor or namespace error");
        }
        // SAFETY: successful openat returned a new owned descriptor.
        let file = unsafe { File::from_raw_fd(descriptor) };
        Ok(Self {
            local: Some(file),
            shared: None,
        })
    }

    pub fn file(&self) -> &File {
        self.local.as_ref().or(self.shared.as_deref()).unwrap()
    }

    pub fn anchor(&mut self) -> Arc<File> {
        Arc::clone(
            self.shared
                .get_or_insert_with(|| Arc::new(self.local.take().unwrap())),
        )
    }

    /// Read a block without allocating names or discarding accounting information.
    pub fn read<'a>(&self, buffer: &'a mut Buffer) -> Result<Option<Block<'a>>, Failure> {
        loop {
            // SAFETY: the kernel may write at most CAPACITY bytes into this exclusive buffer.
            let size = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    self.file().as_raw_fd(),
                    buffer.0.as_mut_ptr().cast::<u8>(),
                    CAPACITY,
                )
            };
            if size < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err("directory enumeration or access error");
            }
            if size == 0 {
                return Ok(None);
            }
            if size as usize > CAPACITY {
                return Err("oversized kernel directory block");
            }
            // SAFETY: only expose the initialized prefix until the next read.
            let bytes = unsafe {
                std::slice::from_raw_parts(buffer.0.as_ptr().cast::<u8>(), size as usize)
            };
            return Ok(Some(Block(bytes)));
        }
    }
}

const CAPACITY: usize = 32768;

pub struct Buffer(std::mem::MaybeUninit<[u8; CAPACITY]>);

impl Default for Buffer {
    #[inline(always)]
    fn default() -> Self {
        Self(std::mem::MaybeUninit::uninit())
    }
}

/// Cheaply copyable for callers which need an exact accounting prepass.
#[derive(Clone, Copy)]
pub struct Block<'a>(&'a [u8]);

impl Block<'_> {
    pub fn byte_len(&self) -> usize {
        self.0.len()
    }
    pub fn max_records(&self) -> usize {
        self.0.len() / 20
    }
}

impl<'a> Iterator for Block<'a> {
    type Item = Result<DirectoryRecord<'a>, Failure>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.0.is_empty() {
            let record = match directory_record(self.0) {
                Ok(record) => record,
                Err(error) => {
                    self.0 = &[];
                    return Some(Err(error));
                }
            };
            self.0 = &self.0[record.length..];
            if !matches!(record.name(), b"." | b"..") {
                return Some(Ok(record));
            }
        }
        None
    }
}

/// A name borrowed from the kernel block, including its checked NUL terminator.
#[derive(Debug)]
pub struct DirectoryRecord<'a> {
    pub inode: u64,
    name: &'a CStr,
    pub dtype: u8,
    pub length: usize,
}

pub fn directory_record(buffer: &[u8]) -> Result<DirectoryRecord<'_>, Failure> {
    if buffer.len() < 20 {
        return Err("short kernel directory record");
    }
    let length = u16::from_ne_bytes([buffer[16], buffer[17]]) as usize;
    if length < 20 || length > buffer.len() {
        return Err("invalid kernel directory record");
    }
    let name = CStr::from_bytes_until_nul(&buffer[19..length])
        .map_err(|_| "unterminated kernel directory name")?;
    if name.to_bytes().is_empty() {
        return Err("empty kernel directory name");
    }
    Ok(DirectoryRecord {
        inode: u64::from_ne_bytes(buffer[..8].try_into().unwrap()),
        name,
        dtype: buffer[18],
        length,
    })
}

impl<'a> DirectoryRecord<'a> {
    pub fn name(&self) -> &'a [u8] {
        self.name.to_bytes()
    }
    pub fn c_name(&self) -> &'a CStr {
        self.name
    }

    /// Physical type as a find-style byte; DT_UNKNOWN requires anchored metadata.
    pub fn kind(&self, directory: &Directory) -> Result<u8, Failure> {
        Ok(match self.dtype {
            libc::DT_DIR => b'd',
            libc::DT_REG => b'f',
            libc::DT_LNK => b'l',
            libc::DT_FIFO => b'p',
            libc::DT_SOCK => b's',
            libc::DT_BLK => b'b',
            libc::DT_CHR => b'c',
            libc::DT_UNKNOWN => {
                let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: the borrowed C string, descriptor and stat storage remain live.
                if unsafe {
                    libc::fstatat(
                        directory.file().as_raw_fd(),
                        self.name.as_ptr(),
                        &mut stat,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } != 0
                {
                    return Err("unknown directory-entry type metadata error");
                }
                match stat.st_mode & libc::S_IFMT {
                    libc::S_IFDIR => b'd',
                    libc::S_IFREG => b'f',
                    libc::S_IFLNK => b'l',
                    libc::S_IFIFO => b'p',
                    libc::S_IFSOCK => b's',
                    libc::S_IFBLK => b'b',
                    libc::S_IFCHR => b'c',
                    _ => return Err("unknown filesystem entry type"),
                }
            }
            _ => return Err("unknown kernel directory-entry type"),
        })
    }
}
