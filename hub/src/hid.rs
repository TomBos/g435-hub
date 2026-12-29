//! HID-обмен с донглом G435 046D:0ACB (FFC0, report 6) и 046D:0ADF (FF00, Holtek bridge).
//!
//! Протокол из deddroid/logitech-g435-battery (MIT) и DsGrilo/G435-Battery-app (MIT).

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::HumanInterfaceDevice::*;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::IO::*;
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

const REPORT_ID: u8 = 6;
const FEATURE_LEN: usize = 64;
const INPUT_LEN: usize = 8;
const ADF_FRAME_LEN: usize = 64;
const ADF_REPORT_LEN: usize = 65;
const ADF_INPUT_LEN: usize = 65;
const ENTER_BOOTLOADER: [u8; 2] = [0x01, 0x03];
const EXIT_BOOTLOADER: [u8; 2] = [0x08, 0x03];
const SEND_COMMAND: [u8; 2] = [0x04, 0x03];
const CAT_OTA: u8 = 0x06;
const CAT_WIRELESS: u8 = 0x0e;
const GET_MODE: u8 = 0xe0;
const SET_MODE: u8 = 0xe1;
const GET_CONNECT: u8 = 0xe3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DongleKind {
    Acb,
    Adf,
}

impl DongleKind {
    pub const fn pid_str(self) -> &'static str {
        match self {
            DongleKind::Acb => "046D:0ACB",
            DongleKind::Adf => "046D:0ADF",
        }
    }
}

#[derive(Debug)]
pub enum Error {
    NotFound,
    HeadsetOff,
    NoReply,
    Win(windows::core::Error),
}

impl Error {
    /// Stable code for the UI, which translates it: the text of the message is never matched.
    pub fn code(&self) -> String {
        match self {
            Error::NotFound => "dongle_missing".into(),
            Error::HeadsetOff => "headset_off".into(),
            Error::NoReply => "no_reply".into(),
            Error::Win(e) => format!("hid_error:{}", e.message()),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::NotFound => write!(f, "dongle not found"),
            Error::HeadsetOff => write!(f, "headset is off"),
            Error::NoReply => write!(f, "no reply from the headset"),
            Error::Win(e) => write!(f, "HID error: {}", e.message()),
        }
    }
}

impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        Error::Win(e)
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Напряжение батареи (мВ) и оценка процента по кривой Li-Po.
pub fn millivolts_to_percent(mv: u16) -> u8 {
    // Верх (≥ 3800 мВ) — кривая Li-Po из deddroid/logitech-g435-battery. Низ откалиброван
    // по разрядке нашей G435 в ночь на 2026-11-02 (простой без звука): время до самовыключения
    // на 3318 мВ в долях паспортных 18 ч. См. docs/battery.md.
    const CURVE: [(u16, u8); 22] = [
        (4200, 100),
        (4150, 95),
        (4100, 90),
        (4050, 85),
        (4000, 80),
        (3950, 75),
        (3900, 70),
        (3850, 62),
        (3800, 55),
        (3750, 41),
        (3720, 34),
        (3705, 29),
        (3700, 27),
        (3690, 17),
        (3675, 11),
        (3650, 9),
        (3600, 7),
        (3550, 5),
        (3500, 4),
        (3450, 2),
        (3400, 1),
        (3300, 0),
    ];
    if mv >= CURVE[0].0 {
        return 100;
    }
    for w in CURVE.windows(2) {
        let ((hi_mv, hi_p), (lo_mv, lo_p)) = (w[0], w[1]);
        if mv >= lo_mv {
            let t = (mv - lo_mv) as f32 / (hi_mv - lo_mv) as f32;
            return (lo_p as f32 + t * (hi_p - lo_p) as f32).round() as u8;
        }
    }
    0
}

fn parse_remote(buf: &[u8], cmd: u8) -> Option<u8> {
    buf.windows(4).find(|w| w[0] == 0x02 && w[1] == 0x00 && w[2] == cmd).map(|w| w[3])
}

fn parse_battery(buf: &[u8]) -> Option<u16> {
    buf.windows(7).find_map(|w| {
        if w[0] == 0x07 && w[1] == 0x00 && w[2] == CAT_OTA && w[3] & 0x80 != 0 && w[4] == 0 {
            let mv = u16::from_le_bytes([w[5], w[6]]);
            (2500..=4600).contains(&mv).then_some(mv)
        } else {
            None
        }
    })
}

fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn build_holtek_frame_raw(hid_cmd: u8, payload: &[u8]) -> [u8; ADF_FRAME_LEN] {
    let mut frame = [0u8; ADF_FRAME_LEN];
    frame[0] = 0x00;
    frame[1] = hid_cmd;
    frame[2] = payload.len().min(frame.len() - 5) as u8;
    let n = frame[2] as usize;
    frame[5..5 + n].copy_from_slice(&payload[..n]);
    let [lo, hi] = crc16_xmodem(&frame).to_le_bytes();
    frame[3] = lo;
    frame[4] = hi;
    frame
}

fn build_holtek_frame(hid_cmd: u8, payload: &[u8]) -> [u8; ADF_REPORT_LEN] {
    let mut out = [0u8; ADF_REPORT_LEN];
    out[1..].copy_from_slice(&build_holtek_frame_raw(hid_cmd, payload));
    out
}

fn adf_probe_log_path() -> PathBuf {
    std::env::temp_dir().join("g435-adf-probe.log")
}

fn log_adf_probe(line: &str) {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(adf_probe_log_path()) {
        let _ = writeln!(f, "{ts} {line}");
    }
}

fn fmt_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

struct VendorCandidate {
    path: Vec<u16>,
    kind: DongleKind,
    caps: HIDP_CAPS,
}

fn find_all_vendor_paths() -> Vec<VendorCandidate> {
    let mut out = Vec::new();
    unsafe {
        let guid = HidD_GetHidGuid();
        let Ok(info) =
            SetupDiGetClassDevsW(Some(&guid), PCWSTR::null(), None, DIGCF_PRESENT | DIGCF_DEVICEINTERFACE)
        else {
            return out;
        };
        let mut index = 0;
        loop {
            let mut iface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(info, None, &guid, index, &mut iface).is_err() {
                break;
            }
            index += 1;
            let mut needed = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(info, &iface, None, 0, Some(&mut needed), None);
            let mut buf = vec![0u8; needed as usize];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(info, &iface, Some(detail), needed, None, None).is_err() {
                continue;
            }
            let path_ptr = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let len = (0..).take_while(|&i| *path_ptr.add(i) != 0).count();
            let path: Vec<u16> = std::slice::from_raw_parts(path_ptr, len + 1).to_vec();
            let lower = String::from_utf16_lossy(&path).to_lowercase();
            let (kind, expected_page) = if lower.contains("vid_046d&pid_0acb") {
                (DongleKind::Acb, 0xffc0)
            } else if lower.contains("vid_046d&pid_0adf") {
                (DongleKind::Adf, 0xff00)
            } else {
                continue;
            };
            let Ok(h) = CreateFileW(
                PCWSTR(path.as_ptr()),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            ) else {
                continue;
            };
            let mut ppd = PHIDP_PREPARSED_DATA::default();
            let mut caps = HIDP_CAPS::default();
            let ok = HidD_GetPreparsedData(h, &mut ppd) && HidP_GetCaps(ppd, &mut caps).is_ok();
            if ok {
                let _ = HidD_FreePreparsedData(ppd);
            }
            let _ = CloseHandle(h);
            if ok && caps.UsagePage == expected_page {
                out.push(VendorCandidate { path, kind, caps });
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(info);
    }
    out
}

/// Путь к коллекции vendor донгла (0ACB -> FFC0, 0ADF -> FF00).
fn find_vendor_path() -> Option<(Vec<u16>, DongleKind)> {
    find_all_vendor_paths().into_iter().next().map(|c| (c.path, c.kind))
}

struct Dongle {
    handle: HANDLE,
    event: HANDLE,
    seq: u8,
    kind: DongleKind,
}

impl Drop for Dongle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Dongle {
    fn open_path(path: &[u16], kind: DongleKind) -> Result<Self> {
        unsafe {
            let handle = CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )?;
            let event = CreateEventW(None, true, false, PCWSTR::null())?;
            Ok(Dongle { handle, event, seq: 1, kind })
        }
    }

    fn open() -> Result<Self> {
        let (path, kind) = find_vendor_path().ok_or(Error::NotFound)?;
        Self::open_path(&path, kind)
    }

    fn read_input_into(&self, buf: &mut [u8], timeout_ms: u32) -> Option<usize> {
        let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
        let mut n = 0u32;
        unsafe {
            let _ = ResetEvent(self.event);
            if ReadFile(self.handle, Some(buf), None, Some(&mut ov)).is_err() {
                if GetLastError() != ERROR_IO_PENDING {
                    return None;
                }
                if WaitForSingleObject(self.event, timeout_ms) != WAIT_OBJECT_0 {
                    let _ = CancelIo(self.handle);
                    let _ = GetOverlappedResult(self.handle, &ov, &mut n, true);
                    return None;
                }
            }
            GetOverlappedResult(self.handle, &ov, &mut n, true).ok()?;
        }
        Some(n as usize)
    }

    fn read_input(&self, timeout_ms: u32) -> Option<[u8; INPUT_LEN]> {
        let mut buf = [0u8; INPUT_LEN];
        self.read_input_into(&mut buf, timeout_ms)?;
        Some(buf)
    }

    fn write_output(&self, report: &[u8], timeout_ms: u32) -> Result<()> {
        let mut ov = OVERLAPPED { hEvent: self.event, ..Default::default() };
        let mut n = 0u32;
        unsafe {
            let _ = ResetEvent(self.event);
            if WriteFile(self.handle, Some(report), None, Some(&mut ov)).is_err() {
                if GetLastError() != ERROR_IO_PENDING {
                    return Err(windows::core::Error::from_thread().into());
                }
                if WaitForSingleObject(self.event, timeout_ms) != WAIT_OBJECT_0 {
                    let _ = CancelIo(self.handle);
                    let _ = GetOverlappedResult(self.handle, &ov, &mut n, true);
                    return Err(Error::NoReply);
                }
            }
            GetOverlappedResult(self.handle, &ov, &mut n, true)?;
        }
        Ok(())
    }

    fn try_get_input_report(&self, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len.max(2)];
        let ok = unsafe { HidD_GetInputReport(self.handle, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
        ok.then_some(buf)
    }

    fn try_get_feature(&self, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len.max(2)];
        let ok = unsafe { HidD_GetFeature(self.handle, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
        ok.then_some(buf)
    }

    /// Feature-отчёт мосту, затем ACK на input endpoint (кнопки громкости пропускаются).
    fn bridge(&self, op: &[u8; 2], body: &[u8]) -> Result<u8> {
        let mut report = [0u8; FEATURE_LEN];
        report[0] = REPORT_ID;
        report[1..3].copy_from_slice(op);
        report[3..3 + body.len()].copy_from_slice(body);
        unsafe {
            if !HidD_SetFeature(self.handle, report.as_ptr() as *const c_void, FEATURE_LEN as u32) {
                return Err(windows::core::Error::from_thread().into());
            }
        }
        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            if let Some(buf) = self.read_input(100)
                && buf[0] == REPORT_ID
            {
                return Ok(buf[1]);
            }
        }
        Err(Error::NoReply)
    }

    fn feature(&self) -> Result<[u8; FEATURE_LEN]> {
        let mut buf = [0u8; FEATURE_LEN];
        buf[0] = REPORT_ID;
        unsafe {
            if !HidD_GetFeature(self.handle, buf.as_mut_ptr() as *mut c_void, FEATURE_LEN as u32) {
                return Err(windows::core::Error::from_thread().into());
            }
        }
        Ok(buf)
    }

    fn drain(&self) -> Result<()> {
        for _ in 0..16 {
            if self.feature()?[1] == 0xff {
                break;
            }
        }
        Ok(())
    }

    fn query<T>(
        &mut self,
        category: u8,
        len: u8,
        payload: &[u8],
        parse: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<Option<T>> {
        let mut cmd = vec![0x50, 0x41, category, self.seq, len];
        cmd.extend_from_slice(payload);
        self.seq = self.seq % 127 + 1;
        let mut msg = vec![cmd.len() as u8];
        msg.extend_from_slice(&cmd);
        self.bridge(&SEND_COMMAND, &msg)?;
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let buf = self.feature()?;
            if buf[1] != 0xff {
                if let Some(v) = parse(&buf) {
                    return Ok(Some(v));
                }
                continue;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(None)
    }

    fn parse_adf_mv(slice: &[u8]) -> Option<u16> {
        slice.windows(2).position(|w| w == b"PI").and_then(|pos| {
            let tail = &slice[pos + 2..];
            if tail.len() >= 2 {
                let val = u16::from_le_bytes([tail[0], tail[1]]);
                (2500..=4600).contains(&val).then_some(val)
            } else {
                None
            }
        })
    }

    fn probe_adf_candidate(&self, idx: usize, caps: &HIDP_CAPS, raw_64: bool) -> Option<u16> {
        let mode_tag = if raw_64 { "raw64" } else { "rep65" };
        let send_pa = |label: &str, cmd: &[u8]| -> Result<()> {
            let mut pkt = Vec::with_capacity(2 + cmd.len());
            pkt.extend_from_slice(b"PA");
            pkt.extend_from_slice(cmd);
            let res = if raw_64 {
                let frame = build_holtek_frame_raw(0x80, &pkt);
                self.write_output(&frame, 500)
            } else {
                let frame = build_holtek_frame(0x80, &pkt);
                self.write_output(&frame, 500)
            };
            match &res {
                Ok(()) => log_adf_probe(&format!("cand#{idx} {mode_tag} TX {label} ok")),
                Err(e) => log_adf_probe(&format!("cand#{idx} {mode_tag} TX {label} err={e}")),
            }
            res
        };

        let init_res = if raw_64 {
            self.write_output(&build_holtek_frame_raw(0x85, &[0x01]), 500)
        } else {
            self.write_output(&build_holtek_frame(0x85, &[0x01]), 500)
        };
        match &init_res {
            Ok(()) => log_adf_probe(&format!("cand#{idx} {mode_tag} TX init_85 ok")),
            Err(e) => {
                log_adf_probe(&format!("cand#{idx} {mode_tag} TX init_85 err={e}"));
                return None;
            }
        }
        if send_pa("mode_on", &[SET_MODE, 0x01]).is_err() {
            return None;
        }
        if send_pa("req_bat", &[0x31]).is_err() {
            let _ = send_pa("mode_off", &[SET_MODE, 0x00]);
            return None;
        }

        let in_len = (caps.InputReportByteLength as usize).clamp(ADF_INPUT_LEN, 128);
        let feat_len = caps.FeatureReportByteLength as usize;
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut mv = None;
        let mut buf = vec![0u8; in_len];
        let mut pkt_count = 0usize;

        while Instant::now() < deadline {
            if let Some(n) = self.read_input_into(&mut buf, 120) {
                let slice = &buf[..n.min(buf.len())];
                pkt_count += 1;
                if pkt_count <= 24 {
                    log_adf_probe(&format!("cand#{idx} {mode_tag} RX#{pkt_count} n={n} hex={}", fmt_hex(slice)));
                }
                if let Some(val) = Self::parse_adf_mv(slice) {
                    mv = Some(val);
                    break;
                }
            }
            if let Some(ir) = self.try_get_input_report(in_len)
                && ir.iter().any(|&b| b != 0)
            {
                log_adf_probe(&format!("cand#{idx} {mode_tag} INREP hex={}", fmt_hex(&ir)));
                if let Some(val) = Self::parse_adf_mv(&ir) {
                    mv = Some(val);
                    break;
                }
            }
            if feat_len > 0
                && let Some(fr) = self.try_get_feature(feat_len)
                && fr.iter().any(|&b| b != 0)
            {
                log_adf_probe(&format!("cand#{idx} {mode_tag} FEAT hex={}", fmt_hex(&fr)));
                if let Some(val) = Self::parse_adf_mv(&fr) {
                    mv = Some(val);
                    break;
                }
            }
        }

        let _ = send_pa("mode_off", &[SET_MODE, 0x00]);
        log_adf_probe(&format!("cand#{idx} {mode_tag} end pkts={pkt_count} mv={mv:?}"));
        mv
    }

    fn read_battery_adf(&self) -> Result<u16> {
        log_adf_probe("=== ADF probe start ===");
        let candidates: Vec<VendorCandidate> = find_all_vendor_paths()
            .into_iter()
            .filter(|c| c.kind == DongleKind::Adf)
            .collect();
        log_adf_probe(&format!("ADF candidates={}", candidates.len()));

        for (idx, cand) in candidates.iter().enumerate() {
            log_adf_probe(&format!(
                "cand#{idx} page=0x{:x} usage=0x{:x} in={} out={} feat={}",
                cand.caps.UsagePage,
                cand.caps.Usage,
                cand.caps.InputReportByteLength,
                cand.caps.OutputReportByteLength,
                cand.caps.FeatureReportByteLength
            ));
            let Ok(dev) = Self::open_path(&cand.path, cand.kind) else {
                log_adf_probe(&format!("cand#{idx} open_path failed"));
                continue;
            };
            if let Some(mv) = dev.probe_adf_candidate(idx, &cand.caps, true) {
                return Ok(mv);
            }
            if let Some(mv) = dev.probe_adf_candidate(idx, &cand.caps, false) {
                return Ok(mv);
            }
        }
        Err(Error::NoReply)
    }
}

/// Режим моста всегда закрывается, даже при ошибке.
struct Session<'a>(&'a mut Dongle);

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if self.0.kind == DongleKind::Acb {
            let _ = self.0.bridge(&EXIT_BOOTLOADER, &[]);
        }
    }
}

/// Чтение с одним повтором: мост иногда не отвечает с первого раза (например, сразу
/// после воспроизведения). «Гарнитура выключена» и «донгл не найден» не повторяются.
pub fn read_battery() -> Result<u16> {
    match read_battery_once() {
        Err(Error::NoReply | Error::Win(_)) => {
            std::thread::sleep(Duration::from_millis(1200));
            read_battery_once()
        }
        r => r,
    }
}

/// Полное чтение: связь, режим (при необходимости ставится 1), три замера напряжения
/// за один сеанс моста; возвращается медиана — одиночный замер шумит на десятки мВ.
fn read_battery_once() -> Result<u16> {
    let mut dongle = Dongle::open()?;
    match dongle.kind {
        DongleKind::Adf => dongle.read_battery_adf(),
        DongleKind::Acb => {
            dongle.bridge(&ENTER_BOOTLOADER, &[])?;
            let s = Session(&mut dongle);
            s.0.drain()?;
            let connected = s.0.query(CAT_WIRELESS, 1, &[GET_CONNECT], |b| parse_remote(b, GET_CONNECT))?;
            if connected == Some(0) {
                return Err(Error::HeadsetOff);
            }
            let mode = s.0.query(CAT_WIRELESS, 1, &[GET_MODE], |b| parse_remote(b, GET_MODE))?;
            if mode != Some(1) {
                s.0.query(CAT_WIRELESS, 2, &[SET_MODE, 0x01], |_| Some(()))?;
            }
            let mut samples = Vec::with_capacity(3);
            for _ in 0..3 {
                if let Some(mv) = s.0.query(CAT_OTA, 1, &[0x00, 0x31], parse_battery)? {
                    samples.push(mv);
                }
            }
            median(&mut samples).ok_or(Error::NoReply)
        }
    }
}

fn median(v: &mut [u16]) -> Option<u16> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

/// Донгл подключён к USB (без обмена с устройством).
pub fn dongle_present() -> bool {
    find_vendor_path().is_some()
}

/// Определённый тип подключённого донгла (`046D:0ACB` или `046D:0ADF`).
pub fn dongle_kind() -> Option<DongleKind> {
    find_vendor_path().map(|(_, k)| k)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn parses_replies() {
        // Ответ нашего донгла 2026-11-01 (docs/battery.md).
        let b = hex("06504901c6272c1e000700068400b80e0000ffff");
        assert_eq!(parse_battery(&b), Some(3768));
        assert_eq!(parse_battery(&hex("06504901c0d64300000700068200d2000000ffff")), None);
        assert_eq!(parse_remote(&hex("0650490ec5000000000200e000ffff"), GET_MODE), Some(0));
        assert_eq!(parse_remote(&hex("0650490ec4000000000200e301ffff"), GET_CONNECT), Some(1));
    }

    #[test]
    fn percent_curve() {
        assert_eq!(millivolts_to_percent(4300), 100);
        assert_eq!(millivolts_to_percent(3768), 46);
        assert_eq!(millivolts_to_percent(3600), 7);
        assert_eq!(millivolts_to_percent(3321), 0);
        assert_eq!(millivolts_to_percent(3300), 0);
    }

    #[test]
    fn holtek_frame_crc_roundtrip() {
        let report = build_holtek_frame(0x85, &[0x01]);
        let mut frame = [0u8; 64];
        frame.copy_from_slice(&report[1..]);
        let crc = u16::from_le_bytes([frame[3], frame[4]]);
        frame[3] = 0;
        frame[4] = 0;
        assert_eq!(crc, crc16_xmodem(&frame));
    }
}
