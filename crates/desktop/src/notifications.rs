/// Displays a native OS notification on a detached thread so the UI never blocks.
pub fn notify_async(title: impl Into<String>, body: impl Into<String>) {
    let title = title.into();
    let body = body.into();
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new()
            .appname("aerodrop")
            .summary(&title)
            .body(&body)
            .show();
    });
}
