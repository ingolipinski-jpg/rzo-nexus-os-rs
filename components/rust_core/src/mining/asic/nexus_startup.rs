//! Nexus BM1373 enumeration and checked initialization on the existing UART.
//! No global mining policy or lifetime reservation. The board owns startup,
//! reset, power protection, and exclusion of other UART users during init.
use super::driver::{Driver, Uart};
use super::{encode_frame, vr_freq_to_reg, RESPONSE_LEN};

const ID_PREFIX: [u8; 6] = [0xaa, 0x55, 0x13, 0x72, 0, 0];
const READ_TIMEOUT_MS: u16 = 100;

#[derive(Debug, PartialEq, Eq)]
enum Rx {
    Frame([u8; RESPONSE_LEN]),
    Idle,
    Fault,
}

fn read_frame(uart: &mut impl Uart) -> Rx {
    let mut frame = [0; RESPONSE_LEN];
    let mut used = 0;
    while used < frame.len() {
        let n = uart.rx(&mut frame[used..], READ_TIMEOUT_MS);
        if n == 0 && used == 0 {
            return Rx::Idle;
        }
        if n <= 0 || n as usize > frame.len() - used {
            return Rx::Fault;
        }
        used += n as usize;
    }
    if frame[..2] != [0xaa, 0x55] {
        return Rx::Fault;
    }
    Rx::Frame(frame)
}

pub(super) fn count_two(uart: &mut impl Uart) -> bool {
    uart.send(&encode_frame(0x52, &[0, 0]));
    for _ in 0..2 {
        match read_frame(uart) {
            Rx::Frame(f) if f[..6] == ID_PREFIX && f[7] == 0 && f[10] & 0x80 == 0 => {}
            _ => return false,
        }
    }
    // As in AP4: exact count followed by an idle read. Not a unique identity
    // proof or an RX CRC check; the physical mapping is still unqualified.
    read_frame(uart) == Rx::Idle
}

/// Checked I/O on the already initialized, exclusively used UART session.
/// TX success means the entire frame has completed. No separate permission flag.
pub trait CheckedUart {
    fn send_checked(&mut self, frame: &[u8]) -> bool;
    fn read_checked(&mut self, out: &mut [u8], timeout_ms: u16) -> i32;
}

struct Checked<'a, T> {
    inner: &'a mut T,
    failed: bool,
}
impl<T: CheckedUart> Uart for Checked<'_, T> {
    fn send(&mut self, data: &[u8]) {
        if !self.failed && !self.inner.send_checked(data) {
            self.failed = true;
        }
    }
    fn send_checked(&mut self, data: &[u8]) -> bool {
        self.send(data);
        !self.failed
    }
    fn rx(&mut self, buf: &mut [u8], timeout_ms: u16) -> i32 {
        if self.failed { return -1; }
        let n = self.inner.read_checked(buf, timeout_ms);
        if n < 0 || n as usize > buf.len() {
            self.failed = true;
            return -1;
        }
        n
    }
    // These are not used in the existing shared register sequence.
    fn clear(&mut self) { self.failed = true; }
    fn delay_ms(&mut self, _: u32) { self.failed = true; }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError { InvalidParameters, Transport, Enumeration }

/// Initialize exactly two BM1373 using the board's real Driver, not a hidden
/// second driver. The caller must complete the normal electrical startup and
/// reset before each call. Errors propagate to the existing board startup;
/// there is no permanent software lock or prohibition on a later valid reset.
pub fn initialize(driver: &Driver, uart: &mut impl CheckedUart,
                  difficulty: u32, vr_hz: u32) -> Result<(), InitError> {
    if difficulty == 0 || difficulty > i32::MAX as u32
        || !matches!(vr_freq_to_reg(vr_hz), Some(reg) if reg != 0) {
        return Err(InitError::InvalidParameters);
    }
    let mut checked = Checked { inner: uart, failed: false };
    let count = driver.init_inner(&mut checked, 2, difficulty, vr_hz, true);
    if checked.failed { return Err(InitError::Transport); }
    if count != 2 { return Err(InitError::Enumeration); }
    Ok(())
}

/// Runtime PLL changes use the same complete-frame TX contract as startup.
pub(crate) fn send_frequency(driver: &Driver, uart: &mut impl CheckedUart, mhz: f32) -> bool {
    let mut checked = Checked { inner: uart, failed: false };
    driver.send_hash_frequency(&mut checked, mhz)
}

/// Send the existing driver's baud switch and check the whole TX completion.
pub fn max_baud(driver: &Driver, uart: &mut impl CheckedUart) -> Option<i32> {
    let mut checked = Checked { inner: uart, failed: false };
    let baud = driver.set_max_baud(&mut checked);
    (!checked.failed && baud > 0).then_some(baud)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Chip;
    use std::collections::VecDeque;
    const ID: [u8; 11] = [0xaa, 0x55, 0x13, 0x72, 0, 0, 0, 0, 0, 0, 0];
    #[derive(Default)]
    struct Mock {
        reads: VecDeque<Vec<u8>>,
        sent: Vec<Vec<u8>>,
        rx_calls: usize,
        fail_send: Option<usize>,
        fail_rx: Option<usize>,
    }
    impl CheckedUart for Mock {
        fn send_checked(&mut self, data: &[u8]) -> bool {
            self.sent.push(data.to_vec());
            self.fail_send != Some(self.sent.len())
        }
        fn read_checked(&mut self, out: &mut [u8], timeout: u16) -> i32 {
            assert_eq!(timeout, 100);
            self.rx_calls += 1;
            if self.fail_rx == Some(self.rx_calls) { return -1; }
            let Some(data) = self.reads.pop_front() else { return 0; };
            if data.len() > out.len() { return data.len() as i32; }
            out[..data.len()].copy_from_slice(&data);
            data.len() as i32
        }
    }
    fn mock() -> Mock {
        Mock { reads: VecDeque::from([ID.to_vec(), ID.to_vec()]), ..Mock::default() }
    }
    fn attempt(m: &mut Mock) -> Result<(), InitError> {
        initialize(&Driver::new(Chip::Bm1373), m, 256, 25_000)
    }
    #[test]
    fn baud_switch_requires_successful_tx() {
        let mut m = Mock::default();
        let d = Driver::new(Chip::Bm1373);
        assert_eq!(max_baud(&d, &mut m), Some(1_000_000));
        m.fail_send = Some(m.sent.len() + 1);
        assert_eq!(max_baud(&d, &mut m), None);
    }
    #[test]
    fn runtime_frequency_requires_complete_tx() {
        let d = Driver::new(Chip::Bm1373);
        let mut m = mock();
        assert_eq!(initialize(&d, &mut m, 256, 25_000), Ok(()));
        m.fail_send = Some(m.sent.len() + 1);
        assert!(!send_frequency(&d, &mut m, 62.5));
        assert!(d.frequency_command_failed());
        assert!(!d.frequency_commanded(62.5));
    }
    #[test]
    fn invalid_parameters_no_io() {
        for (diff, vr) in [(0,25000),(u32::MAX,25000),(256,0),(256,u32::MAX)] {
            let mut m = mock();
            assert_eq!(initialize(&Driver::new(Chip::Bm1373), &mut m, diff, vr), Err(InitError::InvalidParameters));
            assert_eq!((m.sent.len(),m.rx_calls),(0,0));
        }
    }
    #[test]
    fn exact_two_structural_responses_reuse_register_sequence() {
        let mut m = mock();
        assert_eq!(attempt(&mut m), Ok(()));
        assert_eq!(m.rx_calls, 3);
        assert_eq!(m.sent.len(), 26);
        assert_eq!(m.sent[4], encode_frame(0x52,&[0,0]));
        assert_eq!(m.sent[9], encode_frame(0x40,&[0,0]));
        assert_eq!(m.sent[10], encode_frame(0x40,&[16,0]));
        assert_eq!(m.sent.last().unwrap(), &encode_frame(0x51,&[0,0xa4,0x90,0,0xff,0xff]));
    }
    #[test]
    fn split_frames_are_reassembled() {
        let mut m = mock();
        m.reads = std::iter::repeat(ID).take(2).flat_map(|frame| frame.into_iter().map(|b| vec![b])).collect();
        assert_eq!(attempt(&mut m), Ok(()));
        assert_eq!(m.rx_calls, 23);
    }
    #[test]
    fn missing_or_extra_chip_stops_before_addressing() {
        for n in [0,1,3] {
            let mut m = mock();
            m.reads = (0..n).map(|_| ID.to_vec()).collect();
            assert_eq!(attempt(&mut m), Err(InitError::Enumeration));
            assert_eq!(m.sent.len(),5);
        }
    }
    #[test]
    fn wrong_id_register_or_nonce_stops() {
        for (idx, val) in [(0,0),(3,0x70),(5,1),(7,1),(10,0x80)] {
            let mut m = mock();
            let mut bad = ID;
            bad[idx] = val;
            m.reads[1] = bad.to_vec();
            assert_eq!(attempt(&mut m), Err(InitError::Enumeration));
            assert_eq!(m.sent.len(),5);
        }
    }
    #[test]
    fn incomplete_frame_is_not_idle() {
        let mut m = mock();
        m.reads[1].truncate(5);
        assert_eq!(attempt(&mut m), Err(InitError::Enumeration));
        assert_eq!(m.sent.len(),5);
    }
    #[test]
    fn rx_failure_or_overreport_is_transport_fault() {
        let mut m = mock();
        m.fail_rx = Some(3);
        assert_eq!(attempt(&mut m), Err(InitError::Transport));
        assert_eq!(m.sent.len(),5);
        let mut m = mock();
        m.reads[0].push(0);
        assert_eq!(attempt(&mut m), Err(InitError::Transport));
        assert_eq!(m.sent.len(),5);
    }
    #[test]
    fn every_tx_failure_blocks_further_physical_io() {
        for i in 1..=26 {
            let mut m = mock();
            m.fail_send = Some(i);
            assert_eq!(attempt(&mut m), Err(InitError::Transport));
            assert_eq!(m.sent.len(),i);
        }
    }
    #[test]
    fn later_initialization_after_board_reset_is_not_software_locked() {
        let d = Driver::new(Chip::Bm1373);
        let mut bad = mock();
        bad.fail_send = Some(1);
        assert_eq!(initialize(&d, &mut bad, 256, 25_000), Err(InitError::Transport));
        // Mock represents a fresh UART session after a normal board reset.
        let mut good = mock();
        assert_eq!(initialize(&d, &mut good, 256, 25_000), Ok(()));
        assert_eq!(good.sent.len(),26);
    }
}
