use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::virtio_blk::VIRTIO_BLK_ID_BYTES;

pub struct BlockDevice {
    file: File,
    read_only: bool,
    disk_size: u64,
    disk_id: [u8; VIRTIO_BLK_ID_BYTES],
}

impl BlockDevice {
    pub fn open<P: AsRef<Path>>(path: P, read_only: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path.as_ref())?;

        let disk_size = file.metadata()?.len();

        // Generate a disk ID from the file path
        let mut disk_id = [0u8; VIRTIO_BLK_ID_BYTES];
        let path_str = path.as_ref().to_string_lossy();
        let id_bytes = path_str.as_bytes();
        let len = id_bytes.len().min(VIRTIO_BLK_ID_BYTES);
        disk_id[..len].copy_from_slice(&id_bytes[id_bytes.len() - len..]);

        Ok(Self {
            file,
            read_only,
            disk_size,
            disk_id,
        })
    }

    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.file.read_at(buf, offset)
    }

    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        self.file.write_at(buf, offset)
    }

    pub fn flush(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            read_only: self.read_only,
            disk_size: self.disk_size,
            disk_id: self.disk_id,
        })
    }

    pub fn disk_id(&self) -> &[u8; VIRTIO_BLK_ID_BYTES] {
        &self.disk_id
    }

    pub fn disk_size(&self) -> u64 {
        self.disk_size
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}
