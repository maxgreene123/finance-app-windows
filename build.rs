fn main() {
    // Fluent is Slint's Windows 11 widget style; it follows the system's
    // light or dark mode.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");

    // Embed the icon in both .exe files so Explorer and the taskbar show it.
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon/icon.ico");
    res.compile().expect("embedding Windows icon");
}
