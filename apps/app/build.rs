fn main() {
    slint_build::compile("ui/main.slint").unwrap();

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/lanxfer.ico");
        res.set("ProductName", "LanXfer");
        res.set("FileDescription", "Direct Encrypted LAN File Transfer");
        res.set("LegalCopyright", "LanXfer");
        let _ = res.compile();
    }
}
