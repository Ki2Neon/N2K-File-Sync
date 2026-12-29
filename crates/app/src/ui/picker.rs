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
        if (!kind.is_file() && !kind.is_dir())
            || (current == shared && name.eq_ignore_ascii_case("Android"))
        {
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
    let machine = ui.platform.read();
    rsx! {
        div { class: "picker",
            h2 { id: "dialog-title", "同期するファイル" }
            if machine.all_files {
                FileBrowser { root: machine.shared.clone() }
            } else {
                p { "内部ストレージからファイルを選ぶには、Android の設定で「すべてのファイルへのアクセス」を許可する。" }
                button { class: "primary full", onclick: move |_| {
                    if let Err(e) = platform::storage_settings() { ui.error(e); }
                }, {icon("lock")} "アクセス設定を開く" }
            }
        }
    }
}

#[component]
fn FileBrowser(root: PathBuf) -> Element {
    let ui = use_context::<Ui>();
    let mut current = use_signal(|| root.clone());
    let path = current();
    let at_root = path == root;
    let parent = path
        .parent()
        .filter(|p| p.starts_with(&root))
        .unwrap_or(&root)
        .to_path_buf();
    let label = if at_root {
        "内部ストレージ".to_owned()
    } else {
        format!(
            "内部ストレージ/{}",
            path.strip_prefix(&root).unwrap_or(&path).display()
        )
    };
    let mut query = use_signal(String::new);
    let mut limit = use_signal(|| 100usize);
    let listing = use_resource(move || {
        let active = current();
        let shared = root.clone();
        async move {
            tokio::task::spawn_blocking(move || read_items(active, shared))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        }
    });
    let mut go = move |next: PathBuf| {
        query.set(String::new());
        limit.set(100);
        current.set(next);
    };
    let ready = listing.finished();
    let list = listing.read();
    let search = query().to_lowercase();
    rsx! {
        div {
            div { class: "breadcrumbs",
                button { class: "outline square", disabled: at_root, aria_label: "一つ上へ", onclick: move |_| go(parent.clone()), {icon("up")} }
                span { class: "path", "{label}" }
            }
            div { class: "search",
                {icon("search")}
                for location in [&label] {
                    input { key: "{location}", r#type: "search", placeholder: "この場所を絞り込み",
                        oninput: move |e| { query.set(e.value()); limit.set(100); } }
                }
            }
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_distinct_from_navigation_and_android_is_hidden_only_at_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let docs = root.join("Documents");
        fs::create_dir(root.join("Android")).unwrap();
        fs::create_dir_all(docs.join("Android")).unwrap();
        fs::write(root.join("メモ.txt"), b"note").unwrap();
        std::os::unix::fs::symlink(&docs, root.join("link")).unwrap();

        let entries = read_items(root.clone(), root.clone()).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!entries[0].file);
        assert_eq!(entries[0].path, docs);
        assert!(entries[1].file);
        assert_eq!(entries[1].path, root.join("メモ.txt"));
        assert_eq!(read_items(docs, root).unwrap()[0].name, "Android");
    }
}
