use super::{BUFFER_SIZE, POLL, Packet, Transport, UsbStream, check_cancel, check_wait};
use anyhow::{Context, Result, bail, ensure};
use nusb::{
    Device, Endpoint, MaybeFuture,
    descriptors::{ConfigurationDescriptor, TransferType},
    transfer::{
        Buffer, Bulk, Completion, ControlIn, ControlOut, ControlType, Direction, EndpointDirection,
        In, Out, Recipient, TransferError,
    },
};
use std::{
    io,
    sync::{Arc, atomic::AtomicBool},
    thread,
    time::{Duration, Instant},
};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const QUEUE_DEPTH: usize = 8;
const STRINGS: [&[u8]; 4] = [
    b"N2K\0",
    b"N2K Sync\0",
    b"N2K file synchronization\0",
    b"1.0\0",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Opaque, per-attachment identifier. Refresh after unplugging or switching mode.
    pub id: String,
    pub label: String,
    /// AOA is already active, so opening this device does not interrupt MTP.
    pub accessory: bool,
    /// Digest of the USB serial number, when cached by the OS. A routing
    /// hint only: the caller must authenticate the peer on every connection.
    pub key: Option<String>,
}

impl DeviceInfo {
    /// Automatic mode may never switch an unidentified MTP/PTP device.
    pub fn can_reconnect(&self, saved_key: Option<&str>) -> bool {
        self.accessory || (saved_key.is_some() && self.key.as_deref() == saved_key)
    }
}

fn serial_key(serial: Option<&str>) -> Option<String> {
    // VID, PID, address, bus and port can all change during the AOA switch.
    // Do not fall back to a model name or a port shared by other devices.
    let serial = serial?.trim();
    if serial.is_empty()
        || serial.bytes().all(|b| b == b'0')
        || serial.eq_ignore_ascii_case("unknown")
    {
        return None;
    }
    Some(blake3::hash(serial.as_bytes()).to_hex().to_string())
}

fn describe(device: &nusb::DeviceInfo) -> DeviceInfo {
    DeviceInfo {
        id: device_id(device),
        label: label(device),
        accessory: accessory(device),
        key: serial_key(device.serial_number()),
    }
}

fn aoa(vid: u16, pid: u16) -> bool {
    vid == 0x18d1 && matches!(pid, 0x2d00 | 0x2d01 | 0x2d04 | 0x2d05)
}

fn accessory(device: &nusb::DeviceInfo) -> bool {
    aoa(device.vendor_id(), device.product_id())
}

fn phone_interface(class: u8, subclass: u8, protocol: u8) -> bool {
    // MTP/PTP or ADB. ADB is a hint for discovery only.
    matches!((class, subclass, protocol), (6, 1, 1) | (0xff, 0x42, 1))
}

fn candidate(device: &nusb::DeviceInfo) -> bool {
    if accessory(device) {
        return true;
    }
    if device.vendor_id() == 0x18d1 && matches!(device.product_id(), 0x2d02 | 0x2d03) {
        return false; // AOAv2 audio-only, with or without ADB.
    }
    if !matches!(device.class(), 0 | 6 | 0xef | 0xff) {
        return false;
    }
    if phone_interface(device.class(), device.subclass(), device.protocol())
        || device
            .interfaces()
            .any(|i| phone_interface(i.class(), i.subclass(), i.protocol()))
    {
        return true;
    }
    // Some systems do not cache the interfaces. On Windows re-check the
    // actual descriptors before claiming the selected phone's control pipe.
    if device.interfaces().next().is_none() {
        #[cfg(target_os = "windows")]
        if device
            .driver()
            .is_some_and(|d| d.eq_ignore_ascii_case("WinUSB"))
        {
            return true;
        }
        return device
            .product_string()
            .is_some_and(|s| s.to_ascii_lowercase().contains("android"));
    }
    false
}

fn device_id(device: &nusb::DeviceInfo) -> String {
    format!(
        "{}-{:?}-{}-{:04x}-{:04x}-{:?}",
        device.bus_id(),
        device.port_chain(),
        device.device_address(),
        device.vendor_id(),
        device.product_id(),
        device.id(),
    )
}

fn label(device: &nusb::DeviceInfo) -> String {
    let product: String = device
        .product_string()
        .unwrap_or("USB")
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c,
                '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' |
                '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
        .take(40)
        .collect();
    let mode = if accessory(device) { "AOA" } else { "候補" };
    #[cfg(target_os = "windows")]
    let driver_hint = if device.driver().is_some_and(|driver| {
        driver.eq_ignore_ascii_case("WinUSB") || driver.eq_ignore_ascii_case("usbccgp")
    }) {
        ""
    } else {
        " · WinUSB 要確認"
    };
    #[cfg(not(target_os = "windows"))]
    let driver_hint = "";
    format!(
        "{product}  ·  {mode}  {:04X}:{:04X}  #{}{driver_hint}",
        device.vendor_id(),
        device.product_id(),
        device.device_address()
    )
}

/// Enumerate candidates without sending vendor-specific requests.
/// Their actual accessory support is checked only after user selection.
pub fn devices() -> Result<Vec<DeviceInfo>> {
    let mut devices: Vec<_> = nusb::list_devices()
        .wait()
        .context("USB 機器を列挙できない")?
        .filter(candidate)
        .map(|d| describe(&d))
        .collect();
    devices.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
    Ok(devices)
}

fn checked_open(device: &nusb::DeviceInfo) -> Result<Device> {
    let handle = device
        .open()
        .wait()
        .context("USB 機器を開けない。接続とアクセス権を確認")?;
    let desc = handle.device_descriptor();
    ensure!(
        desc.vendor_id() == device.vendor_id() && desc.product_id() == device.product_id(),
        "USB 機器が入れ替わった。接続先を選び直す必要がある"
    );
    Ok(handle)
}

#[cfg(target_os = "windows")]
fn control_interface(device: &Device) -> Result<nusb::Interface> {
    // A composite Android device often has one MTP function and one
    // WinUSB function. Only EP0 device requests are sent before AOA starts.
    let config = device
        .active_configuration()
        .context("USB 設定を取得できない")?;
    for i in config.interface_alt_settings().filter(|i| {
        i.alternate_setting() == 0 && phone_interface(i.class(), i.subclass(), i.protocol())
    }) {
        if let Ok(interface) = device.claim_interface(i.interface_number()).wait() {
            return Ok(interface);
        }
    }
    bail!("切替前の USB 機器にアクセスできない。WinUSB ドライバーと他アプリの使用状況を確認")
}

fn start_accessory(device: &nusb::DeviceInfo, cancel: &AtomicBool) -> Result<()> {
    let handle = checked_open(device)?;
    #[cfg(target_os = "windows")]
    let control = control_interface(&handle)?;
    #[cfg(not(target_os = "windows"))]
    let control = handle;
    check_cancel(cancel)?;
    let version = control
        .control_in(
            ControlIn {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: 51,
                value: 0,
                index: 0,
                length: 2,
            },
            CONTROL_TIMEOUT,
        )
        .wait()
        .context("Android Open Accessory の対応を確認できない")?;
    configure(&version, cancel, |request| {
        control.control_out(request, CONTROL_TIMEOUT).wait()
    })
}

fn configure(
    version: &[u8],
    cancel: &AtomicBool,
    mut send: impl FnMut(ControlOut<'static>) -> Result<(), TransferError>,
) -> Result<()> {
    ensure!(
        matches!(version, [1 | 2, 0]),
        "AOA 1.0 / 2.0 に対応していない"
    );
    for (index, data) in STRINGS.iter().copied().enumerate() {
        check_cancel(cancel)?;
        send(ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: 52,
            value: 0,
            index: index as u16,
            data,
        })
        .context("AOA 識別情報を送信できない")?;
    }
    check_cancel(cancel)?;
    match send(ControlOut {
        control_type: ControlType::Vendor,
        recipient: Recipient::Device,
        request: 53,
        value: 0,
        index: 0,
        data: &[],
    }) {
        // A device can disconnect before reporting completion. The caller
        // still requires an AOA descriptor at this exact physical port.
        Ok(()) | Err(TransferError::Disconnected) => Ok(()),
        Err(err) => Err(err).context("AOA モードに切り替えられない"),
    }
}

/// Open just the selected device. If necessary, switch it into accessory
/// mode, wait for re-enumeration on the same port, then claim only AOA.
pub fn open(id: &str, cancel: Arc<AtomicBool>) -> Result<UsbStream> {
    open_selected(id, cancel, |_| true)
}

/// Return the routing hint from the same enumeration as the device we
/// actually opened, before its mode switch. A caller may remember it only
/// after the selected device has authenticated.
pub fn open_identified(id: &str, cancel: Arc<AtomicBool>) -> Result<(UsbStream, Option<String>)> {
    let mut key = None;
    let stream = open_selected(id, cancel, |device| {
        key = describe(device).key;
        true
    })?;
    Ok((stream, key))
}

/// Recheck the current attachment before any automatic AOA mode switch.
/// A missing serial is never a match, even if both values are missing.
pub fn open_auto(id: &str, saved_key: Option<&str>, cancel: Arc<AtomicBool>) -> Result<UsbStream> {
    open_selected(id, cancel, |device| {
        describe(device).can_reconnect(saved_key)
    })
}

fn open_selected(
    id: &str,
    cancel: Arc<AtomicBool>,
    allowed: impl FnOnce(&nusb::DeviceInfo) -> bool,
) -> Result<UsbStream> {
    check_cancel(&cancel)?;
    let selected = nusb::list_devices()
        .wait()?
        .find(|d| candidate(d) && device_id(d) == id)
        .context("選択した USB 機器が見つからない。機器一覧を更新")?;
    ensure!(
        allowed(&selected),
        "選択した端末を確認できない。USB 機器一覧から選び直す"
    );
    if accessory(&selected) {
        return Ok(UsbStream::new(Host::connect(&selected)?, cancel));
    }
    ensure!(
        !selected.bus_id().is_empty() && !selected.port_chain().is_empty(),
        "USB ポートを特定できないため、AOA 切替を中止した"
    );
    start_accessory(&selected, &cancel)?;
    let started = Instant::now();
    let mut last_error = None;
    while started.elapsed() < RECONNECT_TIMEOUT {
        check_cancel(&cancel)?;
        let same_port = nusb::list_devices().wait()?.find(|d| {
            accessory(d)
                && d.bus_id() == selected.bus_id()
                && d.port_chain() == selected.port_chain()
        });
        if let Some(device) = same_port {
            // On Windows the interface driver may start after the device
            // has already become visible in list_devices().
            match Host::connect(&device) {
                Ok(host) => return Ok(UsbStream::new(host, cancel)),
                Err(err) => last_error = Some(err),
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    if let Some(err) = last_error {
        return Err(err);
    }
    bail!("切替後の同じ USB ポートに AOA 機器が現れない。機器一覧を更新して再選択")
}

#[derive(Debug, PartialEq, Eq)]
struct Pipes {
    interface: u8,
    input: u8,
    output: u8,
}

fn pipes(config: &ConfigurationDescriptor<'_>) -> Result<Pipes> {
    // Android's accessory function is FF/FF/00. In particular, never
    // select an ADB interface (FF/42/01), even if it has two bulk endpoints.
    let iface = config
        .interface_alt_settings()
        .find(|i| {
            i.alternate_setting() == 0 && (i.class(), i.subclass(), i.protocol()) == (0xff, 0xff, 0)
        })
        .context("AOA インターフェースがない")?;
    let address = |direction| {
        iface
            .endpoints()
            .find(|e| {
                e.transfer_type() == TransferType::Bulk
                    && e.direction() == direction
                    && e.address() & 0x0f != 0
                    && matches!(e.max_packet_size(), 8 | 16 | 32 | 64 | 512 | 1024)
            })
            .map(|e| e.address())
            .context("AOA 一括転送用エンドポイントがない")
    };
    Ok(Pipes {
        interface: iface.interface_number(),
        input: address(Direction::In)?,
        output: address(Direction::Out)?,
    })
}

// The boundary with WinUSB. Tests substitute packet queues at this layer,
// keeping the real batching, completion checks, and partial-read handling.
trait Queue: Send {
    fn buffer(&self) -> Buffer;
    fn push(&mut self, buffer: Buffer);
    fn wait(&mut self, timeout: Duration) -> Option<Completion>;
}

impl<D: EndpointDirection> Queue for Endpoint<Bulk, D> {
    fn buffer(&self) -> Buffer {
        self.allocate(BUFFER_SIZE)
    }
    fn push(&mut self, buffer: Buffer) {
        self.submit(buffer)
    }
    fn wait(&mut self, timeout: Duration) -> Option<Completion> {
        self.wait_next_complete(timeout)
    }
}

struct Host<I = Endpoint<Bulk, In>, O = Endpoint<Bulk, Out>> {
    input: I,
    output: O,
    last: Buffer,
    spare: Vec<Buffer>,
}

impl Host {
    fn connect(device: &nusb::DeviceInfo) -> Result<Self> {
        let handle = checked_open(device)?;
        #[cfg(not(target_os = "windows"))]
        if !handle
            .active_configuration()
            .is_ok_and(|c| c.configuration_value() == 1)
        {
            handle
                .set_configuration(1)
                .wait()
                .context("AOA 構成を選択できない")?;
        }
        // WinUSB automatically selects the first configuration.
        let config = handle
            .active_configuration()
            .context("AOA 構成を取得できない")?;
        ensure!(
            config.configuration_value() == 1,
            "AOA 構成 1 が選択されていない"
        );
        let p = pipes(&config)?;
        let interface = handle.claim_interface(p.interface).wait().context(
            "AOA を開けない。アクセサリー側の WinUSB ドライバー、権限、他アプリの使用状況を確認",
        )?;
        let input = interface.endpoint::<Bulk, In>(p.input)?;
        let output = interface.endpoint::<Bulk, Out>(p.output)?;
        Ok(Self::new(input, output))
    }
}

impl<I: Queue, O: Queue> Host<I, O> {
    fn new(mut input: I, output: O) -> Self {
        let last = input.buffer();
        let mut spare = Vec::with_capacity(QUEUE_DEPTH);
        for _ in 0..QUEUE_DEPTH {
            input.push(input.buffer());
            spare.push(output.buffer());
        }
        Self {
            input,
            output,
            last,
            spare,
        }
    }

    fn reap_write(&mut self, cancel: &AtomicBool) -> io::Result<()> {
        let sent = complete(&mut self.output, cancel, Some(Instant::now()))?;
        // With pipelining, retrying a short packet after later packets would
        // corrupt ordering. A failed stream is never reused.
        if sent.actual_len != sent.buffer.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "USB の送信が途中で終了した",
            ));
        }
        self.spare.push(sent.buffer);
        Ok(())
    }
}

fn complete(
    endpoint: &mut impl Queue,
    cancel: &AtomicBool,
    since: Option<Instant>,
) -> io::Result<Completion> {
    loop {
        check_wait(cancel, since)?;
        if let Some(c) = endpoint.wait(POLL) {
            check_cancel(cancel)?;
            if let Err(err) = c.status {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, err));
            }
            return Ok(c);
        }
    }
}

impl<I: Queue, O: Queue> Transport for Host<I, O> {
    fn receive(&mut self, cancel: &AtomicBool, since: Option<Instant>) -> io::Result<&[u8]> {
        loop {
            let done = complete(&mut self.input, cancel, since)?;
            self.input
                .push(std::mem::replace(&mut self.last, done.buffer));
            if !self.last.is_empty() {
                return Ok(&self.last);
            }
            // A zero-length packet ends a USB transfer, not the TLS stream.
        }
    }

    fn send(&mut self, data: &Packet<'_>, cancel: &AtomicBool) -> io::Result<()> {
        if self.spare.is_empty() {
            self.reap_write(cancel)?;
        }
        let mut buffer = self.spare.pop().expect("one buffer per completed write");
        buffer.clear();
        data.copy_to(|part| buffer.extend_from_slice(part));
        self.output.push(buffer);
        Ok(())
    }

    fn drain(&mut self, cancel: &AtomicBool) -> io::Result<()> {
        while self.spare.len() < QUEUE_DEPTH {
            self.reap_write(cancel)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod simulation;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn only_a_saved_serial_or_existing_accessory_permits_auto_open() {
        let original = serial_key(Some("Phone-01234")).unwrap();
        assert_eq!(original, blake3::hash(b"Phone-01234").to_hex().to_string());
        let mut device = DeviceInfo {
            id: "new-address".to_string(),
            label: "different product".to_string(),
            accessory: false,
            key: serial_key(Some("Phone-01234")),
        };
        assert!(device.can_reconnect(Some(&original)));
        assert!(!device.can_reconnect(None));
        device.key = serial_key(Some("Phone-ABCDE"));
        assert!(!device.can_reconnect(Some(&original)));
        for missing in [None, Some(" "), Some("00000"), Some("Unknown")] {
            device.key = serial_key(missing);
            assert_eq!(device.key, None);
            assert!(!device.can_reconnect(None));
            assert!(!device.can_reconnect(Some(&original)));
        }
        device.accessory = true;
        assert!(device.can_reconnect(None));
        assert!(device.can_reconnect(Some(&original)));
    }

    #[test]
    fn only_data_capable_accessory_products_are_accepted() {
        for id in [0x2d00, 0x2d01, 0x2d04, 0x2d05] {
            assert!(aoa(0x18d1, id));
            assert!(!aoa(0x1234, id));
        }
        for id in [0, 0x2d02, 0x2d03, 0x2d06, 0x4ee7] {
            assert!(!aoa(0x18d1, id));
        }
        assert!(phone_interface(6, 1, 1));
        assert!(!phone_interface(3, 1, 1));
        assert!(!phone_interface(8, 6, 80));
    }

    #[test]
    fn both_versions_send_terminated_strings_before_start() {
        for protocol in [1, 2] {
            let mut requests = Vec::new();
            configure(&[protocol, 0], &AtomicBool::new(false), |ctrl| {
                assert_eq!(ctrl.control_type, ControlType::Vendor);
                assert_eq!(ctrl.recipient, Recipient::Device);
                assert_eq!(ctrl.value, 0);
                requests.push((ctrl.request, ctrl.index, ctrl.data));
                Ok(())
            })
            .unwrap();
            assert_eq!(requests.len(), 5);
            assert_eq!(requests[0], (52, 0, b"N2K\0".as_slice()));
            assert_eq!(requests[1], (52, 1, b"N2K Sync\0".as_slice()));
            assert_eq!(requests[3], (52, 3, b"1.0\0".as_slice()));
            assert_eq!(requests[4], (53, 0, b"".as_slice()));
            for (index, &(request, id, text)) in requests[..4].iter().enumerate() {
                assert_eq!((request, id), (52, index as u16));
                assert!(text.len() <= 256 && text.ends_with(&[0]));
            }
        }
    }

    #[test]
    fn invalid_responses_and_cancellation_never_start_accessory_mode() {
        for version in [&[][..], &[1], &[0, 0], &[0, 1], &[3, 0], &[1, 0, 0]] {
            assert!(configure(version, &AtomicBool::new(false), |_| panic!()).is_err());
        }
        let cancel = AtomicBool::new(false);
        let mut count = 0;
        assert!(
            configure(&[2, 0], &cancel, |ctrl| {
                assert_eq!(ctrl.request, 52);
                count += 1;
                cancel.store(true, Ordering::Relaxed);
                Ok(())
            })
            .is_err()
        );
        assert_eq!(count, 1);
        assert!(open("not a device", Arc::new(cancel)).is_err());
        assert!(
            configure(&[1, 0], &AtomicBool::new(false), |ctrl| {
                if ctrl.request == 53 {
                    Err(TransferError::Disconnected)
                } else {
                    Ok(())
                }
            })
            .is_ok()
        );
        assert!(
            configure(&[2, 0], &AtomicBool::new(false), |_| {
                Err(TransferError::Disconnected)
            })
            .is_err()
        );
    }

    #[test]
    fn endpoint_selection_never_uses_adb_or_invalid_pipes() {
        // Synthetic composite configuration. Both interfaces expose bulk
        // endpoints, and ADB is deliberately listed before the accessory.
        let mut raw = [
            9, 2, 55, 0, 2, 1, 0, 0x80, 50, 9, 4, 1, 0, 2, 0xff, 0x42, 1, 0, 7, 5, 0x81, 2, 0, 2,
            0, 7, 5, 0x02, 2, 0, 2, 0, 9, 4, 0, 0, 2, 0xff, 0xff, 0, 0, 7, 5, 0x04, 2, 0, 2, 0, 7,
            5, 0x83, 2, 0, 2, 0,
        ];
        let read = |raw: &[u8]| pipes(&ConfigurationDescriptor::new(raw).unwrap());
        assert_eq!(
            read(&raw).unwrap(),
            Pipes {
                interface: 0,
                input: 0x83,
                output: 4
            }
        );
        raw[38] = 0x42;
        assert!(read(&raw).is_err());
        raw[38] = 0xff;
        raw[51] = 3;
        assert!(read(&raw).is_err());
        raw[51] = 2;
        raw[53] = 0;
        assert!(read(&raw).is_err());
    }
}
