fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/AppIcon.ico");
        res.set("ProductName", "WeShell");
        res.set(
            "FileDescription",
            "WeShell — High-performance GPU-accelerated SSH, SFTP & Terminal client",
        );
        res.set("CompanyName", "MikoYeah");
        res.compile().expect("failed to compile Windows resource");
    }
}
