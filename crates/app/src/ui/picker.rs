use super::*;
use std::fs;

#[derive(Clone)]
struct Item {
    name: String,
    file: bool,
    path: PathBuf,
}

fn read_items(current: PathBuf, shared: PathBuf) -> Result<Vec<Item>, String> {
    let mut items = Vec::new();
    let listing = fs::read_dir(&current).map_err(|e| format!("この場所を開けない。{e}"))?;
    for entry in listing {
        let Ok(entry) = entry else { continue };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if (!kind.is_file() && !kind.is_dir()) || (current == shared && name == "Android") {
            continue;
        }
        items.push(Item {
            name,
            file: kind.is_file(),
            path: entry.path(),
        });
    }
    items.sort_by_cached_key(|item| (item.file, item.name.to_lowercase()));
    Ok(items)
}

#[component]
pub fn Picker() -> Element {
    let ui = use_context::<Ui>();
    let machine = ui.platform.read().clone();
    let mut current = use_signal(|| machine.inbox.clone());
    let root = if current.read().starts_with(&machine.inbox) {
        machine.inbox.clone()
    } else {
        machine.shared.clone()
    };
    let parent = current.read().parent().unwrap_or(&root).to_path_buf();
    let path = current();
    let at_root = path == root;
    let base = if root == machine.inbox {
        "Sync"
    } else {
        "内部ストレージ"
    };
    let label = format!(
        "{base}/{}",
        path.strip_prefix(&root).unwrap_or(&path).display()
    );
    let mut query = use_signal(String::new);
    let mut create = use_signal(|| false);
    let mut name = use_signal(String::new);
    let mut error = use_signal(String::new);
    let mut limit = use_signal(|| 100usize);
    let listing = use_resource(move || {
        let active = current();
        let shared = ui.platform.read().shared.clone();
        async move {
            tokio::task::spawn_blocking(move || read_items(active, shared))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
    });
    let mut go = move |next: PathBuf| {
        query.set(String::new());
        limit.set(100);
        error.set(String::new());
        create.set(false);
        name.set(String::new());
        current.set(next);
    };
    let home = machine.inbox.clone();
    let shared = machine.shared.clone();
    let can_enter = machine.all_files;
    let ready = listing.finished();
    let list = listing.read();
    let search = query().to_lowercase();
    rsx! {
        div { class: "picker",
            h2 { id: "dialog-title", "ファイル・標準の Sync" }
            div { class: "segmented",
                button { class: if root == machine.inbox { "selected" } else { "" },
                    onclick: move |_| go(home.clone()), "標準の Sync" }
                button { class: if root == machine.shared { "selected" } else { "" },
                    onclick: move |_| {
                        if can_enter { go(shared.clone()); }
                        else if let Err(e) = platform::storage_settings() { error.set(e.to_string()); }
                    },
                    if !can_enter { {icon("lock")} }
                    "内部ストレージ"
                }
            }
            if !can_enter {
                p { class: "muted help", "この画面から内部ストレージを開くには「すべてのファイルへのアクセス」が必要。「フォルダーを選択」なら個別に許可できる。" }
            }
            div { class: "breadcrumbs",
                button { class: "outline square", disabled: at_root, aria_label: "一つ上へ", onclick: move |_| go(parent.clone()), {icon("up")} }
                span { class: "path", "{label}" }
                button { class: "plain text-link", aria_label: "新規フォルダー", onclick: move |_| {
                    query.set(String::new());
                    name.set(String::new());
                    error.set(String::new());
                    create.toggle();
                }, {icon("plus")} }
            }
            if create() {
                div { class: "hstack",
                    input { placeholder: "フォルダー名", maxlength: 80, oninput: move |e| name.set(e.value()) }
                    button { class: "outline", onclick: move |_| {
                        let value = name().trim().to_string();
                        if value.is_empty() || value == "." || value.ends_with('.') ||
                            value.chars().any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c)) {
                            error.set("フォルダー名に使用できない文字がある".into());
                            return;
                        }
                        let dest = current().join(value);
                        match fs::create_dir(&dest) {
                            Ok(()) => go(dest),
                            Err(e) => error.set(format!("作成できない。{e}")),
                        }
                    }, "作成" }
                }
            } else {
                div { class: "search",
                    {icon("search")}
                    for location in [&label] {
                        input { key: "{location}", r#type: "search", placeholder: "この場所を絞り込み",
                            oninput: move |e| { query.set(e.value()); limit.set(100); } }
                    }
                }
            }
            if !error.read().is_empty() { p { class: "notice warn", "{error}" } }
            div { class: "items",
                if !ready { p { class: "muted", "読み込み中…" } }
                else {
                    match &*list {
                        Some(Ok(entries)) => {
                            let entries: Vec<_> = entries.iter().filter(|e| search.is_empty() ||
                                e.name.to_lowercase().contains(&search)).take(limit() + 1).cloned().collect();
                            rsx! {
                                if entries.is_empty() { div { class: "muted", "項目なし" } }
                                for entry in entries.iter().take(limit()).cloned() {
                                    button { class: "picker-row", onclick: move |_| {
                                        if entry.file { ui.choose(entry.path.clone()); }
                                        else { go(entry.path.clone()); }
                                    },
                                        {icon(if entry.file { "file" } else { "folder" })}
                                        span { "{entry.name}" }
                                        if !entry.file { {icon("right")} }
                                    }
                                }
                                if entries.len() > limit() {
                                    button { class: "plain text-link", onclick: move |_| limit += 100, "さらに表示" }
                                }
                            }
                        },
                        Some(Err(e)) => rsx! { p { class: "notice warn", "{e}" } },
                        None => rsx! {},
                    }
                }
            }
            button {
                class: "primary full", disabled: path == machine.shared || !ready || !matches!(&*list, Some(Ok(_))),
                onclick: move |_| ui.choose(current()), {icon("folder")} "このフォルダーを選択"
            }
        }
    }
}
