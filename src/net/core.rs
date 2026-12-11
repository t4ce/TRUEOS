use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::net::device::{LinkState, NetDevice};
use crate::net::ring::NetRing;

const RX_QUEUE_SOFT_CAP: usize = crate::allcaps::net::RX_QUEUE_SOFT_CAP;

pub trait VendorAdapter {
    fn mac(&self) -> [u8; 6];
    fn poll_rx(&mut self);
    fn pop_rx(&mut self) -> Option<Vec<u8>>;
    fn transmit(&mut self, frame: &[u8]) -> Result<(), ()>;

    fn transmit_queued(&mut self, frame: &[u8]) -> Result<(), ()> {
        self.transmit(frame)
    }

    fn flush_tx(&mut self) {}

    fn checksum_capabilities(&self) -> smoltcp::phy::ChecksumCapabilities {
        smoltcp::phy::ChecksumCapabilities::default()
    }

    fn transmit_with(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<(), ()>,
    ) -> Result<(), ()> {
        let mut frame = crate::net::ring::alloc_packet_buf(len);
        let result = fill(&mut frame).and_then(|()| self.transmit(&frame));
        crate::net::ring::recycle_packet_buf(frame);
        result
    }

    fn transmit_ready(&mut self) -> bool {
        self.link_state().up
    }

    #[inline]
    fn link_state(&self) -> LinkState {
        LinkState::down()
    }

    #[inline]
    fn pci_device(&self) -> Option<crate::pci::PciDevice> {
        None
    }

    fn bind_ring(&mut self, _ring: *mut NetRing) {}
}

pub struct NetCore<A: VendorAdapter> {
    adapter: A,
    ring: Box<NetRing>,
    rx_queue: VecDeque<Vec<u8>>,
}

impl<A: VendorAdapter> NetCore<A> {
    pub fn new(mut adapter: A, ring: NetRing) -> Self {
        let mut ring = Box::new(ring);
        adapter.bind_ring(&mut *ring as *mut NetRing);
        Self {
            adapter,
            ring,
            rx_queue: VecDeque::with_capacity(RX_QUEUE_SOFT_CAP),
        }
    }

    #[inline]
    pub fn pci_device(&self) -> Option<crate::pci::PciDevice> {
        self.adapter.pci_device()
    }

    pub(crate) fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }
}

impl<A: VendorAdapter> NetDevice for NetCore<A> {
    fn mac(&self) -> [u8; 6] {
        self.adapter.mac()
    }

    fn poll_rx(&mut self) -> bool {
        self.adapter.poll_rx();
        let mut received = false;
        self.ring.poll_rx_each(|packet| {
            received = true;
            if self.rx_queue.len() < RX_QUEUE_SOFT_CAP {
                self.rx_queue.push_back(packet);
            } else {
                crate::net::ring::recycle_packet_buf(packet);
            }
        });
        received
    }

    fn pop_rx(&mut self) -> Option<Vec<u8>> {
        if let Some(pkt) = self.rx_queue.pop_front() {
            return Some(pkt);
        }
        self.adapter.pop_rx()
    }

    fn drain_rx_each(&mut self, limit: usize, f: &mut dyn FnMut(Vec<u8>)) -> usize {
        let mut drained = 0usize;
        while drained < limit {
            let Some(pkt) = self.rx_queue.pop_front() else {
                break;
            };
            drained += 1;
            f(pkt);
        }
        drained
    }

    fn rx_queue_len(&self) -> usize {
        self.rx_queue.len()
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), ()> {
        self.adapter.transmit(frame)
    }

    fn transmit_queued(&mut self, frame: &[u8]) -> Result<(), ()> {
        self.adapter.transmit_queued(frame)
    }

    fn flush_tx(&mut self) {
        self.adapter.flush_tx();
    }

    fn checksum_capabilities(&self) -> smoltcp::phy::ChecksumCapabilities {
        self.adapter.checksum_capabilities()
    }

    fn transmit_with(
        &mut self,
        len: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Result<(), ()>,
    ) -> Result<(), ()> {
        self.adapter.transmit_with(len, fill)
    }

    fn transmit_ready(&mut self) -> bool {
        self.adapter.transmit_ready()
    }

    fn link_state(&self) -> LinkState {
        self.adapter.link_state()
    }
}
