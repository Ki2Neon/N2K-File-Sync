use dioxus::prelude::*;

// The only inner HTML is from static SVGs checked into this package.
pub fn logo() -> Element {
    rsx! { span { class: "logo", aria_hidden: "true", dangerous_inner_html: include_str!("../../assets/logo.svg") } }
}
pub fn icon(name: &str) -> Element {
    let path = match name {
        "bell" => "M6 9a6 6 0 0 1 12 0v4l2 4H4l2-4Zm4 11a2.5 2.5 0 0 0 4 0M12 3V2",
        "clipboard" => {
            "M9 5H6q-2 0-2 2v13q0 2 2 2h12q2 0 2-2V7q0-2-2-2h-3M10 2h4q1 0 1 1v3H9V3q0-1 1-1Zm-2 9h8m-8 5h6"
        }
        "backup" => "M4 8v11q0 2 2 2h12q2 0 2-2V8M3 3h18v5H3ZM12 11v7m-3-3 3 3 3-3",
        "media" => {
            "M5 3h14q2 0 2 2v14q0 2-2 2H5q-2 0-2-2V5q0-2 2-2Zm-2 14 5-5 4 4 3-3 6 5M16 7a1.5 1.5 0 1 1 0 3 1.5 1.5 0 1 1 0-3Z"
        }
        "text" => "M4 8V4h16v4m-8-4v16m-4 0h8",
        "save" => "M12 3v11m-4-4 4 4 4-4M4 15v5h16v-5",
        "open" => "M13 4h7v7m0-7L10 14m0-9H5a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-5",
        "receive" => "M12 3v12m-5-5 5 5 5-5M4 15v4a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-4",
        "filter" => "M3 5h18M6 12h12M10 19h4",
        "sync" => "M20 10a8.1 8.1 0 0 0-14-3L3 10m0-5v5h5m-4 4a8.1 8.1 0 0 0 14 3l3-3m0 5v-5h-5",
        "clock" => "M3 11a9 9 0 1 1 2 7m-2-7V5m0 6h5m4-4v5l3 2",
        "sliders" => {
            "M4 7h6m5 0h5M4 17h2m5 0h9M15 7a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0ZM11 17a2.5 2.5 0 1 1-5 0 2.5 2.5 0 1 1 5 0Z"
        }
        "computer" => "M4 4h16q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V6q0-2 2-2ZM12 17v3m-4 0h8",
        "phone" => "M8 2h8q2 0 2 2v16q0 2-2 2H8q-2 0-2-2V4q0-2 2-2Zm3 17h2",
        "shield" => "M12 2 4 5v6q0 7 8 11 8-4 8-11V5ZM8.6 11.5l2.5 2.5 4.6-5",
        "folder" => "M2.5 7V6q0-2 2-2h5l2.4 2.6h7.6q2 0 2 2V18q0 2-2 2h-15q-2 0-2-2ZM3 10.4h18",
        "file" => "M13 2H6q-2 0-2 2v16q0 2 2 2h12q2 0 2-2V9Zm0 0v7h7m-12 4h8m-8 4h5",
        "transfer" => "M3 7h17l-4-4m5 14H4l4 4",
        "wifi" => "M2 8q10-9 20 0M5.5 12q6.5-6 13 0m-9.6 3.5q3.1-3 6.2 0M12 19h.01",
        "usb" => {
            "M12 17V3m-3 3 3-4 3 4m-3 11-6-5v-2m6 4 6-4V8M14.4 19.4a2.4 2.4 0 1 1-4.8 0 2.4 2.4 0 0 1 4.8 0ZM7.4 8.5a1.4 1.4 0 1 1-2.8 0 1.4 1.4 0 0 1 2.8 0ZM16.6 5.2h2.8V8h-2.8Z"
        }
        "link" => {
            "M10 13a5 5 0 0 0 7 0l3-3a5 5 0 0 0-7-7l-2 2m3 6a5 5 0 0 0-7 0l-3 3a5 5 0 0 0 7 7l2-2"
        }
        "arrow" => "M4 12h16m-6-6 6 6-6 6",
        "back" => "M20 12H4m6 6-6-6 6-6",
        "right" => "m9 5 7 7-7 7",
        "down" => "m6 9 6 6 6-6",
        "plus" => "M5 12h14M12 5v14",
        "search" => "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0Zm-2 5 6 6",
        "check" => "m5 12 4 4L19 6",
        "close" => "M6 6l12 12M6 18 18 6",
        "info" => "M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0ZM12 11v6M12 7h.01",
        "alert" => "M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0ZM12 7v6m0 4h.01",
        "up" => "M12 19V4m-6 6 6-6 6 6",
        "lock" => "M7 10V7a5 5 0 1 1 10 0v3M6 10h12q2 0 2 2v7q0 2-2 2H6q-2 0-2-2v-7q0-2 2-2Zm6 4v3",
        "bin" => "M3 6h18M9 6V3h6v3M6 6l1 15h10l1-15m-8 4v7m4-7v7",
        "edit" => "m4 15.5 12-12a2 2 0 0 1 3 0l1.5 1.5a2 2 0 0 1 0 3l-12 12L3 21Zm10-10 4.5 4.5",
        "radio" => {
            "M3 7a10 10 0 0 0 0 10M7 9a6 6 0 0 0 0 6M21 7a10 10 0 0 1 0 10m-4-8a6 6 0 0 1 0 6m-3-3a2 2 0 1 1-4 0 2 2 0 1 1 4 0Z"
        }
        "qr" => "M3 3h7v7H3zM14 3h7v7h-7zM3 14h7v7H3zM14 14h3v3h4v4m-7-1v1m7-7h.01",
        "scan" => {
            "M3 9V5q0-2 2-2h4m6 0h4q2 0 2 2v4M3 15v4q0 2 2 2h4m6 0h4q2 0 2-2v-4M4 12h16M8 7v1m4-1v1m4-1v1m-8 8v1m4-1v1m4-1v1"
        }
        "devices" => {
            "M12 16H4q-2 0-2-2V6q0-2 2-2h13q2 0 2 2v1M9 16v3m-4 0h7M16 10h5q1 0 1 1v9q0 1-1 1h-5q-1 0-1-1v-9q0-1 1-1Zm2.5 8.5h.01"
        }
        "settings" => {
            "M9 4l1-2h4l1 2 2.5 1.4L20 5l2 3.5-1.6 2V13l1.6 2-2 3.5-2.5-.2L15 20l-1 2h-4l-1-2-2.5-1.6L4 19l-2-3.5 1.6-2v-3L2 8.5 4 5l2.5.4Z M15.5 12a3.5 3.5 0 1 1-7 0 3.5 3.5 0 1 1 7 0Z"
        }
        "sun" => {
            "M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0ZM12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.4 1.4m11.2 11.2L19 19M5 19l1.4-1.4M17.6 6.4L19 5"
        }
        "moon" => "M20.5 15.5A9 9 0 0 1 8.5 3.5a9 9 0 1 0 12 12Z",
        "auto" => "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0ZM12 3v18m3-16v14m3-12v10",
        "code" => "M5 8h16M3 16h16M10 3 6 21m12-18-4 18",
        "pause" => "M8 5v14m8-14v14",
        "play" => "M6 4v16l13-8Z",
        "pulse" => "M2 12h5l3-8 4 16 3-8h5",
        "stack" => "M12 3 2 8l10 5 10-5ZM2 12l10 5 10-5M2 16l10 5 10-5",
        _ => "",
    };
    rsx! {
        svg {
            class: "icon", width: "20", height: "20", view_box: "0 0 24 24", fill: "none",
            stroke: "currentColor", stroke_width: "1.85", stroke_linecap: "round", stroke_linejoin: "round",
            "aria-hidden": "true", path { d: path }
        }
    }
}
