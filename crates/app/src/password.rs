//! Unlock before the sync engine or a WebView starts. Passwords never enter
//! the renderer, command-line arguments, environment or settings.
use anyhow::{Context, Result, ensure};
use gtk::{Dialog, DialogFlags, Entry, InputPurpose, Label, ResponseType, Window, prelude::*};
use zeroize::Zeroizing;

pub(super) fn prompt(create: bool) -> Result<Zeroizing<String>> {
    ensure!(
        !gtk::is_initialized() || gtk::is_initialized_main_thread(),
        "端末鍵を開き直すには N2K を再起動"
    );
    gtk::init().context("パスワード入力画面を開けない")?;
    let dialog = Dialog::with_buttons(
        Some("N2K の端末鍵"),
        None::<&Window>,
        DialogFlags::MODAL,
        &[
            ("キャンセル", ResponseType::Cancel),
            (if create { "設定する" } else { "開く" }, ResponseType::Ok),
        ],
    );
    dialog.set_default_response(ResponseType::Ok);
    dialog.set_resizable(false);
    let content = dialog.content_area();
    content.set_border_width(18);
    content.set_spacing(10);
    let message = if create {
        "Secret Service を利用できないため、端末鍵をパスワードで保護する。\n起動時に毎回必要。忘れると機器の登録を復元できない。"
    } else {
        "N2K の端末鍵を保護するパスワードを入力"
    };
    content.add(&Label::new(Some(message)));
    let field = |label| {
        let input = Entry::builder()
            .visibility(false)
            .input_purpose(InputPurpose::Password)
            .activates_default(true)
            .placeholder_text(label)
            .build();
        content.add(&input);
        input
    };
    let first = field("パスワード");
    let second = create.then(|| field("パスワードを再入力"));
    let error = Label::new(None);
    content.add(&error);
    dialog.show_all();
    first.grab_focus();
    let result = loop {
        if dialog.run() != ResponseType::Ok {
            break Err(anyhow::anyhow!("端末鍵のパスワード入力を中止した"));
        }
        let password = Zeroizing::new(first.text().to_string());
        if password.trim().is_empty() {
            error.set_text("空白以外の文字を入力");
        } else if second
            .as_ref()
            .is_some_and(|entry| entry.text().as_str() != password.as_str())
        {
            error.set_text("入力したパスワードが一致しない");
        } else {
            break Ok(password);
        }
    };
    first.set_text("");
    if let Some(second) = second {
        second.set_text("");
    }
    dialog.close();
    result
}
