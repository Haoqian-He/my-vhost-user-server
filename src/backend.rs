use std::io;
use std::ops::Deref;
use std::os::unix::io::AsRawFd;

use log::{error, warn};
use vhost::vhost_user::message::{VhostUserProtocolFeatures, VhostUserVirtioFeatures};
use vhost_user_backend::{VhostUserBackendMut, VringRwLock, VringT};
use virtio_bindings::bindings::virtio_blk::{
    VIRTIO_BLK_F_FLUSH, VIRTIO_BLK_F_RO, VIRTIO_BLK_F_SEG_MAX, VIRTIO_BLK_F_SIZE_MAX,
};
use virtio_bindings::bindings::virtio_ring::{
    VIRTIO_RING_F_EVENT_IDX, VIRTIO_RING_F_INDIRECT_DESC,
};
use virtio_queue::QueueT;
use vm_memory::{
    ByteValued, Bytes, GuestAddressSpace, GuestMemory, GuestMemoryAtomic, GuestMemoryLoadGuard,
    GuestMemoryMmap,
};
use vmm_sys_util::epoll::EventSet;
use vmm_sys_util::event::{EventConsumer, EventNotifier};

use crate::block_io::BlockDevice;
use crate::virtio_blk::{
    BlkRequest, VirtioBlkConfig, VirtioBlkReqHeader, SECTOR_SIZE, VIRTIO_BLK_ID_BYTES,
    VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP,
};

const QUEUE_SIZE: usize = 256;

type GuestMem = GuestMemoryMmap<()>;

pub struct VhostUserBlkBackend {
    disk: BlockDevice,
    event_idx: bool,
    num_queues: usize,
    poll_count: u32,
    mem: Option<GuestMemoryLoadGuard<GuestMem>>,
}

impl VhostUserBlkBackend {
    pub fn new(disk: BlockDevice, num_queues: usize, poll_count: u32) -> Self {
        Self {
            disk,
            event_idx: false,
            num_queues,
            poll_count,
            mem: None,
        }
    }

    fn process_queue(&mut self, vring: &VringRwLock) -> Result<(), io::Error> {
        let mem = self
            .mem
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no guest memory"))?
            .clone();

        let mut used_descs = Vec::new();

        {
            let mut vring_state = vring.get_mut();
            let queue = vring_state.get_queue_mut();

            while let Some(mut desc_chain) = queue.pop_descriptor_chain(mem.clone()) {
                let len = match self.process_one_request(&mut desc_chain) {
                    Ok(n) => n,
                    Err(e) => {
                        error!("failed to process request: {}", e);
                        0
                    }
                };
                used_descs.push((desc_chain.head_index(), len));
            }
        }

        if !used_descs.is_empty() {
            let mut vring_state = vring.get_mut();
            let queue = vring_state.get_queue_mut();
            for (head, len) in &used_descs {
                queue.add_used(mem.deref(), *head, *len).map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("add_used failed: {}", e))
                })?;
            }
            if self.event_idx {
                if queue
                    .needs_notification(mem.deref())
                    .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?
                {
                    vring.signal_used_queue().map_err(|e| {
                        io::Error::new(io::ErrorKind::Other, format!("signal failed: {}", e))
                    })?;
                }
            } else {
                vring.signal_used_queue().map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("signal failed: {}", e))
                })?;
            }
        }

        Ok(())
    }

    fn process_one_request<M>(
        &mut self,
        desc_chain: &mut virtio_queue::DescriptorChain<M>,
    ) -> Result<u32, io::Error>
    where
        M: Deref,
        M::Target: vm_memory::GuestMemory,
    {
        let mem = self
            .mem
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "no guest memory"))?;

        // Read the request header (16 bytes) from the first descriptor
        let desc = desc_chain
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing header descriptor"))?;

        let header: VirtioBlkReqHeader = mem
            .read_obj(desc.addr())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("read header: {}", e)))?;

        let request = BlkRequest::parse(&header);
        let mut total_len: u32 = 0;

        match request {
            BlkRequest::Read { sector } => {
                let mut offset = sector * SECTOR_SIZE;

                loop {
                    let desc = desc_chain.next().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing descriptor")
                    })?;

                    if desc.len() == 1 && desc.is_write_only() {
                        mem.write_obj(VIRTIO_BLK_S_OK, desc.addr()).map_err(|e| {
                            io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                        })?;
                        total_len += 1;
                        break;
                    }

                    let len = desc.len() as usize;
                    // Zero-copy: pread directly into guest memory
                    let guest_ptr = mem.get_host_address(desc.addr()).map_err(|e| {
                        io::Error::new(io::ErrorKind::Other, format!("get host addr: {}", e))
                    })?;
                    let fd = self.disk.file().as_raw_fd();
                    let n = unsafe {
                        libc::pread(fd, guest_ptr as *mut libc::c_void, len, offset as libc::off_t)
                    };
                    if n < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let n = n as u32;
                    total_len += n;
                    offset += n as u64;
                }
            }
            BlkRequest::Write { sector } => {
                if self.disk.read_only() {
                    while let Some(desc) = desc_chain.next() {
                        if desc.len() == 1 && desc.is_write_only() {
                            mem.write_obj(VIRTIO_BLK_S_IOERR, desc.addr()).map_err(|e| {
                                io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                            })?;
                            total_len += 1;
                            break;
                        }
                    }
                    return Ok(total_len);
                }

                let mut offset = sector * SECTOR_SIZE;

                loop {
                    let desc = desc_chain.next().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "missing descriptor")
                    })?;

                    if desc.len() == 1 && desc.is_write_only() {
                        mem.write_obj(VIRTIO_BLK_S_OK, desc.addr()).map_err(|e| {
                            io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                        })?;
                        total_len += 1;
                        break;
                    }

                    let len = desc.len() as usize;
                    // Zero-copy: pwrite directly from guest memory
                    let guest_ptr = mem.get_host_address(desc.addr()).map_err(|e| {
                        io::Error::new(io::ErrorKind::Other, format!("get host addr: {}", e))
                    })?;
                    let fd = self.disk.file().as_raw_fd();
                    let n = unsafe {
                        libc::pwrite(fd, guest_ptr as *const libc::c_void, len, offset as libc::off_t)
                    };
                    if n < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    offset += n as u64;
                }
            }
            BlkRequest::Flush => {
                self.disk.flush()?;
                let desc = desc_chain
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing status"))?;
                mem.write_obj(VIRTIO_BLK_S_OK, desc.addr()).map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                })?;
                total_len += 1;
            }
            BlkRequest::GetId => {
                let desc = desc_chain
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing data desc"))?;
                let id = self.disk.disk_id();
                let len = (desc.len() as usize).min(VIRTIO_BLK_ID_BYTES);
                mem.write(&id[..len], desc.addr()).map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("write id: {}", e))
                })?;
                total_len += len as u32;

                let desc = desc_chain
                    .next()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing status"))?;
                mem.write_obj(VIRTIO_BLK_S_OK, desc.addr()).map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                })?;
                total_len += 1;
            }
            BlkRequest::Unsupported(t) => {
                warn!("unsupported request type: {}", t);
                while let Some(desc) = desc_chain.next() {
                    if desc.is_write_only() {
                        mem.write_obj(VIRTIO_BLK_S_UNSUPP, desc.addr()).map_err(|e| {
                            io::Error::new(io::ErrorKind::Other, format!("write status: {}", e))
                        })?;
                        total_len += 1;
                        break;
                    }
                }
            }
        }

        Ok(total_len)
    }
}

impl VhostUserBackendMut for VhostUserBlkBackend {
    type Bitmap = ();
    type Vring = VringRwLock;

    fn num_queues(&self) -> usize {
        self.num_queues
    }

    fn max_queue_size(&self) -> usize {
        QUEUE_SIZE
    }

    fn features(&self) -> u64 {
        1 << virtio_bindings::bindings::virtio_config::VIRTIO_F_VERSION_1
            | 1 << VIRTIO_RING_F_EVENT_IDX
            | 1 << VIRTIO_RING_F_INDIRECT_DESC
            | 1 << VIRTIO_BLK_F_FLUSH
            | 1 << VIRTIO_BLK_F_SIZE_MAX
            | 1 << VIRTIO_BLK_F_SEG_MAX
            | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits()
            | if self.disk.read_only() {
                1 << VIRTIO_BLK_F_RO
            } else {
                0
            }
    }

    fn protocol_features(&self) -> VhostUserProtocolFeatures {
        VhostUserProtocolFeatures::CONFIG
    }

    fn get_config(&self, offset: u32, size: u32) -> Vec<u8> {
        let config = VirtioBlkConfig {
            capacity: self.disk.disk_size() / SECTOR_SIZE,
            size_max: 65536,
            seg_max: 128,
        };

        let config_bytes = config.as_slice();
        let offset = offset as usize;
        let size = size as usize;

        if offset >= config_bytes.len() {
            return vec![0; size];
        }

        let end = (offset + size).min(config_bytes.len());
        config_bytes[offset..end].to_vec()
    }

    fn set_event_idx(&mut self, enabled: bool) {
        self.event_idx = enabled;
    }

    fn update_memory(
        &mut self,
        mem: GuestMemoryAtomic<GuestMemoryMmap>,
    ) -> io::Result<()> {
        self.mem = Some(mem.memory());
        Ok(())
    }

    fn handle_event(
        &mut self,
        device_event: u16,
        evset: EventSet,
        vrings: &[VringRwLock],
        _thread_id: usize,
    ) -> io::Result<()> {
        if evset != EventSet::IN {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "unexpected event type",
            ));
        }

        if device_event as usize >= vrings.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid device event: {}", device_event),
            ));
        }

        let vring = &vrings[device_event as usize];

        if self.event_idx {
            loop {
                vring.disable_notification().map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("disable notification: {}", e))
                })?;

                self.process_queue(vring)?;

                // Poll mode: spin for poll_count iterations before re-enabling notifications
                if self.poll_count > 0 {
                    let mut found = false;
                    for _ in 0..self.poll_count {
                        self.process_queue(vring)?;
                        // Check if there are more descriptors by trying again
                        std::hint::spin_loop();
                        found = true;
                    }
                    if found {
                        self.process_queue(vring)?;
                    }
                }

                if !vring.enable_notification().map_err(|e| {
                    io::Error::new(io::ErrorKind::Other, format!("enable notification: {}", e))
                })? {
                    break;
                }
            }
        } else {
            self.process_queue(vring)?;
        }

        Ok(())
    }

    fn exit_event(&self, _thread_index: usize) -> Option<(EventConsumer, EventNotifier)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_blk::{VirtioBlkReqHeader, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_UNSUPP};
    use std::io::Write as IoWrite;
    use tempfile::NamedTempFile;
    use virtio_bindings::bindings::virtio_ring::{VRING_DESC_F_NEXT, VRING_DESC_F_WRITE};
    use virtio_queue::mock::MockSplitQueue;
    use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};
    use virtio_queue::desc::split::Descriptor;
    use virtio_queue::desc::RawDescriptor;

    fn setup_mem() -> GuestMemoryMmap {
        // 64MB guest memory
        GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), 0x400_0000)]).unwrap()
    }

    fn create_backend(read_only: bool) -> (VhostUserBlkBackend, NamedTempFile) {
        let mut tmpfile = NamedTempFile::new().unwrap();
        // Write 1MB of test data
        let data = vec![0xABu8; 1024 * 1024];
        tmpfile.write_all(&data).unwrap();
        tmpfile.flush().unwrap();

        let disk = BlockDevice::open(tmpfile.path(), read_only).unwrap();
        let backend = VhostUserBlkBackend::new(disk, 1, 0);
        (backend, tmpfile)
    }

    fn make_raw_descs(descs: &[(u64, u32, u16)]) -> Vec<RawDescriptor> {
        descs
            .iter()
            .enumerate()
            .map(|(i, (addr, len, flags))| {
                let mut f = *flags;
                let next = if i < descs.len() - 1 {
                    f |= VRING_DESC_F_NEXT as u16;
                    (i + 1) as u16
                } else {
                    0
                };
                RawDescriptor::from(Descriptor::new(*addr, *len, f, next))
            })
            .collect()
    }

    #[test]
    fn test_features() {
        let (backend, _tmp) = create_backend(false);
        let feats = backend.features();
        // Check VERSION_1 is set
        assert!(feats & (1 << virtio_bindings::bindings::virtio_config::VIRTIO_F_VERSION_1) != 0);
        // Check FLUSH is set
        assert!(feats & (1 << VIRTIO_BLK_F_FLUSH) != 0);
        // Check RO is NOT set when not read_only
        assert!(feats & (1 << VIRTIO_BLK_F_RO) == 0);
    }

    #[test]
    fn test_features_read_only() {
        let (backend, _tmp) = create_backend(true);
        let feats = backend.features();
        assert!(feats & (1 << VIRTIO_BLK_F_RO) != 0);
    }

    #[test]
    fn test_config_space() {
        let (backend, _tmp) = create_backend(false);
        let config_bytes = backend.get_config(0, 16);
        let config: VirtioBlkConfig =
            *vm_memory::ByteValued::from_slice(&config_bytes).unwrap();
        // 1MB file = 2048 sectors
        assert_eq!(config.capacity, 2048);
        assert_eq!(config.size_max, 65536);
        assert_eq!(config.seg_max, 128);
    }

    #[test]
    fn test_read_request() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(false);

        // Set mem on backend (we use a ref-based approach)
        // For testing process_one_request, we need GuestMemoryLoadGuard.
        // Instead, we can use the GuestMemoryAtomic approach.
        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        // Layout:
        // 0x10_0000: request header (16 bytes)
        // 0x20_0000: data buffer (512 bytes, write-only from device)
        // 0x30_0000: status byte (1 byte, write-only from device)
        let header = VirtioBlkReqHeader {
            request_type: crate::virtio_blk::VIRTIO_BLK_T_IN,
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),        // header (device-readable)
            (0x20_0000, 512, w),                  // data (device-writable)
            (0x30_0000, 1, w),                    // status (device-writable)
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();

        // Should have written 512 data bytes + 1 status byte
        assert_eq!(len, 513);

        // Check status is OK
        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_OK);

        // Check data was read (should be 0xAB since we filled the file with 0xAB)
        let mut data = [0u8; 512];
        mem.read(&mut data, GuestAddress(0x20_0000)).unwrap();
        assert!(data.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn test_write_request() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(false);

        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        let header = VirtioBlkReqHeader {
            request_type: crate::virtio_blk::VIRTIO_BLK_T_OUT,
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        // Write pattern data to guest memory
        let pattern = vec![0x42u8; 512];
        mem.write(&pattern, GuestAddress(0x20_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),    // header
            (0x20_0000, 512, 0),              // data (device-readable for write)
            (0x30_0000, 1, w),                // status
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();
        assert_eq!(len, 1); // only status byte written

        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_OK);

        // Verify data was written to disk by reading it back
        let mut readback = [0u8; 512];
        backend.disk.read_at(&mut readback, 0).unwrap();
        assert!(readback.iter().all(|&b| b == 0x42));
    }

    #[test]
    fn test_flush_request() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(false);

        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        let header = VirtioBlkReqHeader {
            request_type: crate::virtio_blk::VIRTIO_BLK_T_FLUSH,
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),
            (0x30_0000, 1, w),
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();
        assert_eq!(len, 1);

        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_OK);
    }

    #[test]
    fn test_get_id() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(false);

        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        let header = VirtioBlkReqHeader {
            request_type: crate::virtio_blk::VIRTIO_BLK_T_GET_ID,
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),
            (0x20_0000, 20, w),    // id buffer
            (0x30_0000, 1, w),     // status
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();
        // 20 bytes id + 1 status
        assert_eq!(len, 21);

        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_OK);
    }

    #[test]
    fn test_unsupported_request() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(false);

        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        let header = VirtioBlkReqHeader {
            request_type: 0xFF, // unsupported
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),
            (0x30_0000, 1, w),
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();
        assert_eq!(len, 1);

        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_UNSUPP);
    }

    #[test]
    fn test_read_only_reject_write() {
        let mem = setup_mem();
        let (mut backend, _tmp) = create_backend(true);

        let atomic_mem = GuestMemoryAtomic::new(mem.clone());
        backend.mem = Some(atomic_mem.memory());

        let header = VirtioBlkReqHeader {
            request_type: crate::virtio_blk::VIRTIO_BLK_T_OUT,
            reserved: 0,
            sector: 0,
        };
        mem.write_obj(header, GuestAddress(0x10_0000)).unwrap();

        let w = VRING_DESC_F_WRITE as u16;
        let descs = [
            (0x10_0000u64, 16u32, 0u16),
            (0x20_0000, 512, 0),       // data (readable)
            (0x30_0000, 1, w),         // status
        ];

        let mock = MockSplitQueue::create(&mem, GuestAddress(0), 16);
        let raw_descs = make_raw_descs(&descs);
        let mut chain = mock.build_multiple_desc_chains(&raw_descs).unwrap();
        let len = backend.process_one_request(&mut chain).unwrap();
        assert_eq!(len, 1);

        let status: u8 = mem.read_obj(GuestAddress(0x30_0000)).unwrap();
        assert_eq!(status, VIRTIO_BLK_S_IOERR);
    }
}
