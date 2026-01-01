use eframe::egui;
use rfd::FileDialog;
use std::sync::{Arc, Mutex};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use rusb::{Context, UsbContext};
use hound::WavReader;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::fs::OpenOptions;

#[derive(PartialEq, Clone, Copy, Debug)]
enum AppTab {
    Broadcast,
    Receive,
}

#[derive(Clone, Debug)]
struct UsbDeviceEntry {
    name: String,
    vid: u16,
    pid: u16,
}

#[derive(Clone, Debug)]
struct AuracastStation {
    address: String,
    name: String,
    rssi: i8,
}

#[derive(Serialize, Deserialize, Clone)]
struct AppConfig {
    dark_mode: bool,
    debug_mode: bool,
    broadcast_name: String,
    filter_query: String,
    pinned_addresses: Vec<String>,
    loop_audio: bool,
    broadcast_gain: f32,
    log_to_file: bool, // New: Persistence for file logging
    first_run: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            dark_mode: true,
            debug_mode: false,
            broadcast_name: "AuraCaster_Stream".to_string(),
            filter_query: "".to_string(),
            pinned_addresses: Vec::new(),
            loop_audio: false,
            broadcast_gain: 1.0,
            log_to_file: false,
            first_run: true,
        }
    }
}

struct AuracastApp {
    current_tab: AppTab,
    selected_file: Option<String>,
    sample_rate: u32, 
    config: AppConfig,
    logs: Arc<Mutex<String>>,
    stations: Arc<Mutex<Vec<AuracastStation>>>, 
    is_active: bool,
    is_scanning: bool,
    progress: f32, 
    volume_level: f32, 
    waveform_history: Vec<f32>, 
    rt: Runtime,
    discovered_devices: Vec<UsbDeviceEntry>,
    selected_usb_index: Option<usize>,
    usb_status: bool,
    progress_rx: mpsc::Receiver<(f32, f32)>, 
    progress_tx: mpsc::Sender<(f32, f32)>,
}

impl AuracastApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let config: AppConfig = cc.storage
            .and_then(|s| eframe::get_value(s, eframe::APP_KEY))
            .unwrap_or_default();

        let (tx, rx) = mpsc::channel(100);
        Self {
            current_tab: AppTab::Broadcast,
            selected_file: None,
            sample_rate: 0,
            config,
            logs: Arc::new(Mutex::new("--- AuraCaster Standby ---\n".to_string())),
            stations: Arc::new(Mutex::new(Vec::new())),
            is_active: false,
            is_scanning: false,
            progress: 0.0,
            volume_level: 0.0,
            waveform_history: vec![0.0; 50],
            rt: Runtime::new().unwrap(),
            discovered_devices: Vec::new(),
            selected_usb_index: None,
            usb_status: false,
            progress_tx: tx,
            progress_rx: rx,
        }
    }

    fn log(&self, msg: &str) {
        let time = chrono::Local::now().format("%H:%M:%S");
        let formatted = format!("[{}] {}\n", time, msg);
        
        // UI Logging
        if let Ok(mut logs) = self.logs.lock() {
            logs.push_str(&formatted);
        }

        // File Logging (persistent)
        if self.config.log_to_file {
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open("session_log.txt") 
            {
                let _ = writeln!(file, "[{}] {}", time, msg);
            }
        }
    }

    fn export_stations_to_csv(&self) {
        let stations = self.stations.lock().unwrap().clone();
        if stations.is_empty() { return; }

        if let Some(path) = FileDialog::new()
            .set_file_name("auracast_stations.csv")
            .add_filter("CSV File", &["csv"])
            .save_file() 
        {
            match std::fs::File::create(&path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "Name,Address,RSSI_dBm");
                    for s in stations {
                        let _ = writeln!(file, "{},{},{}", s.name, s.address, s.rssi);
                    }
                    self.log(&format!("Exported stations to {}", path.display()));
                }
                Err(e) => self.log(&format!("Export failed: {}", e)),
            }
        }
    }

    fn check_driver_status(&mut self) {
        if let Some(idx) = self.selected_usb_index {
            let dev = &self.discovered_devices[idx];
            match rusb::open_device_with_vid_pid(dev.vid, dev.pid) {
                Some(_) => { 
                    self.usb_status = true;
                    self.log(&format!("Verified Driver: {}", dev.name));
                }
                None => { 
                    self.usb_status = false;
                    self.log("Access Denied: Is WinUSB installed?");
                }
            }
        }
    }

    fn probe_usb_hardware(&mut self) {
        self.log("Scanning USB bus...");
        self.discovered_devices.clear();
        if let Ok(context) = Context::new() {
            if let Ok(devices) = context.devices() {
                for device in devices.iter() {
                    if let Ok(desc) = device.device_descriptor() {
                        if desc.class_code() == 0xE0 && desc.sub_class_code() == 0x01 {
                            let name = format!("BT Dongle [{:04x}:{:04x}]", desc.vendor_id(), desc.product_id());
                            self.discovered_devices.push(UsbDeviceEntry { vid: desc.vendor_id(), pid: desc.product_id(), name });
                        }
                    }
                }
            }
        }
    }

    fn start_event_listener(&self, handle: Arc<rusb::DeviceHandle<rusb::GlobalContext>>) {
        let stations_mutex = Arc::clone(&self.stations);
        
        self.rt.spawn(async move {
            let mut buf = [0u8; 256];
            loop {
                match handle.read_bulk(0x81, &mut buf, std::time::Duration::from_millis(500)) {
                    Ok(len) => {
                        let data = &buf[..len];
                        if len > 12 && data[0] == 0x04 && data[1] == 0x3E && data[3] == 0x02 {
                            let addr = format!("{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", 
                                data[10], data[9], data[8], data[7], data[6], data[5]);
                            let rssi = data[len - 1] as i8;
                            
                            let mut name = "Unknown".to_string();
                            let adv_data = &data[12..len-1];
                            let mut pos = 0;
                            while pos + 1 < adv_data.len() {
                                let ad_len = adv_data[pos] as usize;
                                if pos + 1 + ad_len > adv_data.len() { break; }
                                let ad_type = adv_data[pos + 1];
                                if ad_type == 0x09 || ad_type == 0x08 {
                                    if let Ok(n) = String::from_utf8(adv_data[pos+2..pos+1+ad_len].to_vec()) {
                                        name = n;
                                    }
                                }
                                pos += ad_len + 1;
                            }

                            if let Ok(mut stations) = stations_mutex.lock() {
                                if let Some(s) = stations.iter_mut().find(|s| s.address == addr) {
                                    s.rssi = rssi;
                                    s.name = name;
                                } else {
                                    stations.push(AuracastStation { address: addr, name, rssi });
                                }
                            }
                        }
                    }
                    Err(rusb::Error::Timeout) => continue,
                    Err(_) => break,
                }
            }
        });
    }

    fn toggle_scan(&mut self) {
        if self.is_scanning { self.is_scanning = false; return; }
        if let Some(idx) = self.selected_usb_index {
            let dev = self.discovered_devices[idx].clone();
            if let Some(handle) = rusb::open_device_with_vid_pid(dev.vid, dev.pid) {
                let arc_handle = Arc::new(handle);
                self.start_event_listener(Arc::clone(&arc_handle));
                self.is_scanning = true;
                self.log("Scan initiated...");
                self.rt.spawn(async move {
                    let _ = arc_handle.claim_interface(0);
                    let _ = arc_handle.write_bulk(0x01, &[0x01, 0x0B, 0x20, 0x07, 0x00, 0x10, 0x00, 0x10, 0x00, 0x00, 0x00], std::time::Duration::from_millis(100));
                    let _ = arc_handle.write_bulk(0x01, &[0x01, 0x0C, 0x20, 0x02, 0x01, 0x01], std::time::Duration::from_millis(100));
                });
            }
        }
    }

    fn start_broadcast_sequence(&mut self) {
        let path = match &self.selected_file { Some(p) => p.clone(), None => return };
        let progress_tx = self.progress_tx.clone();
        let loop_enabled = self.config.loop_audio;
        let gain = self.config.broadcast_gain;
        self.is_active = true;
        self.log(&format!("Broadcast Start: {} | Gain: {:.1}x", self.config.broadcast_name, gain));

        self.rt.spawn(async move {
            loop {
                if let Ok(mut reader) = WavReader::open(&path) {
                    let spec = reader.spec();
                    let samples_per_10ms = (spec.sample_rate as u32 * 10) / 1000;
                    let total_samples = reader.duration();
                    let mut current = 0;

                    while current < total_samples {
                        let chunk: Vec<i16> = reader.samples::<i16>().take(samples_per_10ms as usize).map(|s| s.unwrap_or(0)).collect();
                        if chunk.is_empty() { break; }
                        let sum_sq = chunk.iter().map(|&s| ((s as f32 * gain) as f32).powi(2)).sum::<f32>();
                        let rms = (sum_sq / chunk.len() as f32).sqrt() / 32768.0;
                        current += samples_per_10ms;
                        if progress_tx.try_send((current as f32 / total_samples as f32, rms)).is_err() { return; }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
                if !loop_enabled { break; }
            }
            let _ = progress_tx.try_send((1.0, 0.0));
        });
    }

    fn draw_waveform(&self, ui: &mut egui::Ui) {
        let (rect, _response) = ui.allocate_at_least(egui::vec2(ui.available_width(), 40.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let bg_color = if self.config.dark_mode { egui::Color32::from_gray(30) } else { egui::Color32::from_gray(220) };
        painter.rect_filled(rect, 4.0, bg_color);
        let bar_count = self.waveform_history.len();
        let bar_width = rect.width() / bar_count as f32;
        let middle_y = rect.center().y;
        for (i, &vol) in self.waveform_history.iter().enumerate() {
            let h = (vol * rect.height() * 2.5).clamp(2.0, rect.height() - 4.0);
            let x = rect.left() + i as f32 * bar_width;
            let color = egui::Color32::from_rgb(0, 180 + (vol * 75.0).min(75.0) as u8, 255);
            painter.line_segment([egui::pos2(x + bar_width/2.0, middle_y - h/2.0), egui::pos2(x + bar_width/2.0, middle_y + h/2.0)], egui::Stroke::new(2.5, color));
        }
    }
}

impl eframe::App for AuracastApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.config);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.set_visuals(if self.config.dark_mode { egui::Visuals::dark() } else { egui::Visuals::light() });
        
        while let Ok((p, v)) = self.progress_rx.try_recv() { 
            self.progress = p; self.volume_level = v;
            self.waveform_history.remove(0); self.waveform_history.push(v);
            if p >= 1.0 && !self.config.loop_audio { self.is_active = false; }
            ctx.request_repaint();
        }

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.heading("🚀 AuraCaster");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(if self.config.dark_mode { "🌙" } else { "☀" }).clicked() { self.config.dark_mode = !self.config.dark_mode; }
                    ui.checkbox(&mut self.config.debug_mode, "🛠 Debug");
                });
            });
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label("Adapter:");
                    let label = self.selected_usb_index.map(|i| self.discovered_devices[i].name.clone()).unwrap_or_else(|| "None Selected".into());
                    let combo = egui::ComboBox::from_id_salt("hw_sel").selected_text(label).width(200.0).show_ui(ui, |ui| {
                        for (i, d) in self.discovered_devices.iter().enumerate() {
                            ui.selectable_value(&mut self.selected_usb_index, Some(i), &d.name);
                        }
                    });
                    if combo.response.changed() { self.check_driver_status(); }
                    if ui.button("🔄 Scan USB").clicked() { self.probe_usb_hardware(); }
                    if self.usb_status { ui.label(egui::RichText::new("ONLINE").color(egui::Color32::GREEN).small()); }
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.current_tab, AppTab::Broadcast, "Broadcast");
                ui.selectable_value(&mut self.current_tab, AppTab::Receive, "Receive");
            });
            ui.separator();

            match self.current_tab {
                AppTab::Broadcast => {
                    ui.group(|ui| {
                        ui.label("Stream Name:");
                        ui.text_edit_singleline(&mut self.config.broadcast_name);
                        ui.horizontal(|ui| {
                            if ui.button("📁 Load .WAV").clicked() {
                                if let Some(p) = FileDialog::new().add_filter("wav", &["wav"]).pick_file() {
                                    if let Ok(r) = WavReader::open(p.display().to_string()) {
                                        self.sample_rate = r.spec().sample_rate;
                                        self.selected_file = Some(p.display().to_string());
                                    }
                                }
                            }
                            if let Some(f) = &self.selected_file { ui.label(format!("File: {} ({}Hz)", f.split('\\').last().unwrap_or(""), self.sample_rate)); }
                        });
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.config.loop_audio, "🔁 Loop Audio");
                            ui.add_space(20.0); ui.label("Gain:");
                            ui.add(egui::Slider::new(&mut self.config.broadcast_gain, 0.0..=2.0).text("x"));
                        });
                    });
                    ui.add_space(10.0);
                    if self.is_active {
                        ui.group(|ui| {
                            ui.label("Broadcasting...");
                            self.draw_waveform(ui);
                            ui.add(egui::ProgressBar::new(self.progress).show_percentage());
                            if ui.button("⏹ STOP").clicked() { self.is_active = false; }
                        });
                    } else {
                        ui.add_enabled_ui(self.usb_status && self.selected_file.is_some(), |ui| {
                            if ui.button("🚀 LAUNCH AURACAST").clicked() { self.start_broadcast_sequence(); }
                        });
                    }
                },
                AppTab::Receive => {
                    ui.horizontal(|ui| {
                        ui.label("Filter:");
                        ui.add(egui::TextEdit::singleline(&mut self.config.filter_query).hint_text("Search..."));
                        if ui.button(if self.is_scanning { "⏹ Stop" } else { "🔍 Scan" }).clicked() { self.toggle_scan(); }
                        if ui.button("📥 Export CSV").clicked() { self.export_stations_to_csv(); }
                    });
                    ui.add_space(5.0);
                    let display_list: Vec<AuracastStation> = {
                        let mut stations = self.stations.lock().unwrap();
                        stations.sort_by(|a, b| {
                            let a_p = self.config.pinned_addresses.contains(&a.address);
                            let b_p = self.config.pinned_addresses.contains(&b.address);
                            b_p.cmp(&a_p).then(a.name.cmp(&b.name))
                        });
                        let filter = self.config.filter_query.to_lowercase();
                        stations.iter().filter(|s| filter.is_empty() || s.name.to_lowercase().contains(&filter)).cloned().collect()
                    };
                    egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                        egui::Grid::new("st_grid").striped(true).min_col_width(50.0).show(ui, |ui| {
                            ui.label("Sgnl"); ui.label("Name"); ui.label("RSSI"); ui.label("Address"); ui.end_row();
                            for s in display_list {
                                let pinned = self.config.pinned_addresses.contains(&s.address);
                                let sig_icon = if s.rssi > -60 { "📶" } else if s.rssi > -80 { "🛜" } else { "🔉" };
                                ui.label(sig_icon);
                                let name_label = ui.label(if pinned { format!("📌 {}", s.name) } else { s.name.clone() });
                                let rssi_label = ui.label(format!("{} dBm", s.rssi));
                                let addr_label = ui.label(&s.address);
                                let row_rect = name_label.rect.union(rssi_label.rect).union(addr_label.rect);
                                let row_resp = ui.interact(row_rect, ui.id().with(&s.address), egui::Sense::click());
                                row_resp.context_menu(|ui| {
                                    if ui.button("📋 Copy Address").clicked() { ui.output_mut(|o| o.copied_text = s.address.clone()); ui.close_menu(); }
                                    if ui.button(if pinned { "📍 Unpin" } else { "📌 Pin" }).clicked() {
                                        if pinned { self.config.pinned_addresses.retain(|a| a != &s.address); }
                                        else { self.config.pinned_addresses.push(s.address.clone()); }
                                        ui.close_menu();
                                    }
                                });
                                ui.end_row();
                            }
                        });
                    });
                }
            }
            ui.add_space(10.0);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label("SYSTEM LOG");
                    ui.checkbox(&mut self.config.log_to_file, "💾 Log to File");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("🗑 Clear").clicked() {
                            if let Ok(mut l) = self.logs.lock() { *l = "--- Logs Cleared ---\n".to_string(); }
                        }
                    });
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).max_height(100.0).show(ui, |ui| {
                    if let Ok(mut l) = self.logs.lock() { ui.add(egui::TextEdit::multiline(&mut *l).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY)); }
                });
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([480.0, 630.0]),
        ..Default::default()
    };
    eframe::run_native("AuraCaster", options, Box::new(|cc| Ok(Box::new(AuracastApp::new(cc)))))
}
