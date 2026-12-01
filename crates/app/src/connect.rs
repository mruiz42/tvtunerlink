//! The connect screen: type the tuner's address, check it answers, then go on. The
//! address is saved by the caller only after a successful connect.

use eframe::egui::{self, Align, Color32, Layout, RichText};

use device::{Device, Discover};

use crate::jobs::Job;

type Answer = Result<(Device, Discover), device::Error>;

pub struct Connect {
    input: String,
    error: Option<String>,
    job: Option<(String, Job<Answer>)>,
}

impl Connect {
    /// `prefill`: the remembered address. With `auto`, connecting starts right away
    /// (launch with a remembered tuner).
    pub fn new(ctx: &egui::Context, prefill: Option<String>, auto: bool) -> Self {
        let mut c = Self {
            input: prefill.unwrap_or_default(),
            error: None,
            job: None,
        };
        if auto && !c.input.trim().is_empty() {
            c.start(ctx);
        }
        c
    }

    fn start(&mut self, ctx: &egui::Context) {
        let input = self.input.trim().to_string();
        if let Err(e) = device::Host::parse(&input) {
            self.error = Some(e.to_string());
            return;
        }
        self.error = None;
        let i = input.clone();
        self.job = Some((input, Job::spawn(ctx, move || Device::connect(&i))));
    }

    /// Draw it; returns the device once one answered.
    pub fn ui(&mut self, ui: &mut egui::Ui) -> Option<(Device, Discover)> {
        if let Some((_, job)) = &self.job
            && let Some(answer) = job.poll()
        {
            self.job = None;
            match answer {
                Ok(ok) => return Some(ok),
                Err(e) => self.error = Some(e.to_string()),
            }
        }
        let mut submit = false;
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            ui.add_space((ui.available_height() * 0.25).max(24.0));
            ui.label(RichText::new("tvtunerlink").size(30.0).strong());
            ui.label(RichText::new("Watch live TV from your HDHomeRun tuner").weak());
            ui.add_space(24.0);
            ui.label("Tuner address");
            let busy = self.job.is_some();
            let edit = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut self.input)
                    .hint_text("IP address or host name")
                    .desired_width(260.0)
                    .id_salt("connect-host"),
            );
            if !busy && self.input.is_empty() && !edit.has_focus() {
                edit.request_focus();
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            ui.add_space(8.0);
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting…");
                });
            } else if ui
                .add_sized([120.0, 28.0], egui::Button::new("Connect"))
                .clicked()
            {
                submit = true;
            }
            if let Some(e) = &self.error {
                ui.add_space(8.0);
                ui.label(RichText::new(e).color(Color32::from_rgb(235, 110, 100)));
            }
            ui.add_space(32.0);
            ui.label(
                RichText::new(
                    "Unofficial app; not affiliated with SiliconDust. \
                     HDHomeRun is a trademark of SiliconDust USA, Inc.",
                )
                .small()
                .weak(),
            );
        });
        if submit && self.job.is_none() {
            self.start(ui.ctx());
        }
        None
    }
}
