fn main() {
    // Windows 11 widgets; follow the system light/dark mode.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");

    // Icon for Explorer and the taskbar.
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon/icon.ico");
    res.compile().expect("embedding Windows icon");
}
