//! Pictures of the dialogs that keep a window of their own, drawn from the
//! scripted port, in the states worth checking by eye. Run them with
//! the preview tool (`dialog-*`).

use egui::Ui;

use crate::ui::preview::{Scene, Stage};

use super::dialogs::{CodeDialog, Dialog, MaCodeDialog, PasswordDialog, ReportDialog, SendspinDialog};
use super::port::*;
use super::words::w;
use crate::model::text::Lang;
use super::scripted::{ScriptedSettings, State};

/// Every scene of the dialogs.
pub fn scenes() -> Vec<Scene> {
    vec![
        Scene { name: "dialog-pairing-code", size: [720.0, 400.0], draw: pairing_code },
        Scene { name: "dialog-pairing-code-two-digits", size: [720.0, 400.0], draw: |ui, stage| {
            ui.input_mut(|i| i.events.push(egui::Event::Text("12".into())));
            pairing_code(ui, stage);
        }},
        Scene { name: "dialog-pairing-code-unfocused", size: [720.0, 400.0], draw: |ui, stage| {
            ui.input_mut(|i| i.focused = false);
            pairing_code(ui, stage);
        }},
        Scene { name: "dialog-pairing-code-starting", size: [720.0, 400.0], draw: |ui, _| dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::Starting)) },
        Scene { name: "dialog-pairing-code-checking", size: [720.0, 400.0], draw: |ui, _| dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::Checking)) },
        Scene { name: "dialog-pairing-code-no-answer", size: [720.0, 400.0], draw: |ui, _| dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::NoAnswer)) },
        Scene { name: "dialog-pairing-code-wrong", size: [720.0, 400.0], draw: pairing_wrong },
        Scene { name: "dialog-pairing-code-timed-out", size: [720.0, 400.0], draw: pairing_timed_out },
        Scene { name: "dialog-password", size: [520.0, 320.0], draw: password },
        Scene { name: "dialog-password-connect", size: [520.0, 320.0], draw: |ui, _| dialog(ui, Dialog::Password(PasswordDialog::to_connect("office", "Office")), |_| ()) },
        Scene { name: "dialog-welcome-password-once", size: [520.0, 320.0], draw: |ui, _| {
            let mut d = PasswordDialog::change("office", "Office");
            d.after = AfterPassword::Chime(crate::model::SpeakerId::new("office"));
            dialog(ui, Dialog::Password(d), |s| s.password_once = true);
        }},
        Scene { name: "dialog-welcome-password", size: [520.0, 320.0], draw: |ui, _| {
            let mut d = PasswordDialog::change("office", "Office");
            d.after = AfterPassword::Chime(crate::model::SpeakerId::new("office"));
            dialog(ui, Dialog::Password(d), |_| ());
        }},
        Scene { name: "dialog-password-wrong", size: [520.0, 360.0], draw: password_wrong },
        Scene { name: "dialog-sendspin-printed", size: [560.0, 300.0], draw: |ui, _| {
            dialog(ui, Dialog::Sendspin(SendspinDialog::new("desk")), |s| {
                sendspin_ask(false)(s);
                if let Some(Wanted::SendspinCode(ask)) = &mut s.wanted { ask.kind = crate::sendspin_app::PairPromptKind::StaticCodeOrToken; ask.seconds_left = None; }
            });
        }},
        Scene { name: "dialog-discard-draft", size: [840.0, 560.0], draw: |ui, _| {
            dialog(ui, Dialog::Discard(Box::new(Dialog::Report(ReportDialog::with_text(REPORT)))), |_| ());
        }},
        Scene { name: "dialog-sendspin-code", size: [560.0, 300.0], draw: sendspin },
        Scene { name: "dialog-sendspin-identity", size: [560.0, 360.0], draw: sendspin_identity },
        Scene { name: "dialog-music-assistant-code", size: [600.0, 340.0], draw: ma_code },
        Scene { name: "dialog-music-assistant-code-small", size: [360.0, 300.0], draw: ma_code },
        Scene { name: "dialog-pairing-code-small", size: [360.0, 300.0], draw: pairing_code },
        Scene { name: "dialog-report-without-speakers", size: [840.0, 560.0], draw: |ui, _| {
            let mut d = ReportDialog::with_text(REPORT);
            d.parts = Some(ReportParts { speakers: false, ..ReportParts::default() });
            dialog(ui, Dialog::Report(d), |_| ());
        }},
        Scene { name: "dialog-report-saving", size: [840.0, 560.0], draw: |ui, _| report_save(ui, None) },
        Scene { name: "dialog-report-saved", size: [840.0, 560.0], draw: |ui, _| report_save(ui, Some(ReportSave::Saved("report.txt".into()))) },
        Scene { name: "dialog-report-save-failed", size: [840.0, 560.0], draw: |ui, _| report_save(ui, Some(ReportSave::Failed)) },
        Scene { name: "dialog-report-copied", size: [840.0, 560.0], draw: |ui, _| report_result(ui, w!(Lang::English, SetReportCopied), true) },
        Scene { name: "dialog-report-issue-open", size: [840.0, 560.0], draw: |ui, _| report_result(ui, w!(Lang::English, SetIssueOpened), true) },
        Scene { name: "dialog-report-browser-failed", size: [840.0, 560.0], draw: |ui, _| report_result(ui, w!(Lang::English, SetIssueNotOpened, address = &format!("{}/issues/new", super::real::REPOSITORY)), false) },
        Scene { name: "dialog-report-small", size: [360.0, 300.0], draw: report },
        Scene { name: "dialog-report", size: [840.0, 560.0], draw: report },
    ]
}

/// `d` drawn with the scripted app changed by `f`.
fn dialog(ui: &mut Ui, mut d: Dialog, f: impl FnOnce(&mut State)) {
    let port = ScriptedSettings::new();
    port.set(f);
    let _ = d.show_in(ui, &port);
}

fn code_ask(stage: CodeStage) -> impl FnOnce(&mut State) {
    move |s: &mut State| s.wanted = Some(Wanted::PairingCode(CodeAsk { id: "den".into(), name: "Den TV".into(), stage, seconds_left: Some(102) }))
}

fn pairing_code(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::Showing));
}

fn pairing_wrong(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::Wrong));
}

fn pairing_timed_out(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Code(CodeDialog::new("den")), code_ask(CodeStage::TimedOut));
}

fn password(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Password(PasswordDialog::change("office", "Office")), |_| ());
}

fn password_wrong(ui: &mut Ui, _: &mut Stage) {
    let mut d = PasswordDialog::change("office", "Office");
    d.id = "office".into();
    dialog(ui, Dialog::Password(d), |s| {
        s.wanted = Some(Wanted::Password(PasswordAsk { id: "office".into(), name: "Office".into(), wrong: true, once: false }));
    });
}

fn sendspin_ask(identity_changed: bool) -> impl FnOnce(&mut State) {
    move |s: &mut State| {
        s.wanted = Some(Wanted::SendspinCode(SendspinAsk {
            id: "desk".into(),
            name: "Desk Speaker".into(),
            kind: crate::sendspin_app::PairPromptKind::LiveCode,
            seconds_left: Some(160),
            identity_changed,
            lost: false,
            wrong: false,
        }))
    }
}

fn sendspin(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Sendspin(SendspinDialog::new("desk")), sendspin_ask(false));
}

fn sendspin_identity(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Sendspin(SendspinDialog::new("desk")), sendspin_ask(true));
}

fn ma_code(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::MaCode(MaCodeDialog::default()), |s| {
        s.wanted = Some(Wanted::MaCode(MaCodeShow { code: "482917".into(), server: "Music Assistant (Home)".into(), seconds_left: Some(102) }));
    });
}

const REPORT: &str = "Bedroom plays for about two seconds, then stops. Only the left one plays.";

fn report_save(ui: &mut Ui, result: Option<ReportSave>) {
    let mut d = ReportDialog::with_text(REPORT);
    d.saving = Some(match result {
        Some(result) => {
            let (sender, receiver) = crossbeam_channel::bounded(1);
            sender.send(result).unwrap();
            receiver
        }
        None => crossbeam_channel::never(),
    });
    dialog(ui, Dialog::Report(d), |_| ());
}

fn report_result(ui: &mut Ui, message: String, success: bool) {
    use crate::ui::text::Mark;
    let mut d = ReportDialog::with_text(REPORT);
    d.done = Some((if success { Mark::Done } else { Mark::Warning }, message));
    dialog(ui, Dialog::Report(d), |_| ());
}

fn report(ui: &mut Ui, _: &mut Stage) {
    dialog(ui, Dialog::Report(ReportDialog::with_text(REPORT)), |_| ());
}
