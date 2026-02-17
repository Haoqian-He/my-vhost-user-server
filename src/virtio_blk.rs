use vm_memory::ByteValued;

// Virtio-blk request types
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

// Virtio-blk status codes
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

pub const SECTOR_SIZE: u64 = 512;
pub const VIRTIO_BLK_ID_BYTES: usize = 20;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct VirtioBlkReqHeader {
    pub request_type: u32,
    pub reserved: u32,
    pub sector: u64,
}

// SAFETY: VirtioBlkReqHeader is a #[repr(C)] struct with only primitive fields,
// no padding issues, and is naturally aligned at 16 bytes.
unsafe impl ByteValued for VirtioBlkReqHeader {}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct VirtioBlkConfig {
    pub capacity: u64,
    pub size_max: u32,
    pub seg_max: u32,
}

// SAFETY: VirtioBlkConfig is a #[repr(C)] struct with only primitive fields.
unsafe impl ByteValued for VirtioBlkConfig {}

#[derive(Debug)]
pub enum BlkRequest {
    Read { sector: u64 },
    Write { sector: u64 },
    Flush,
    GetId,
    Unsupported(u32),
}

impl BlkRequest {
    pub fn parse(header: &VirtioBlkReqHeader) -> Self {
        match header.request_type {
            VIRTIO_BLK_T_IN => BlkRequest::Read {
                sector: header.sector,
            },
            VIRTIO_BLK_T_OUT => BlkRequest::Write {
                sector: header.sector,
            },
            VIRTIO_BLK_T_FLUSH => BlkRequest::Flush,
            VIRTIO_BLK_T_GET_ID => BlkRequest::GetId,
            other => BlkRequest::Unsupported(other),
        }
    }
}
