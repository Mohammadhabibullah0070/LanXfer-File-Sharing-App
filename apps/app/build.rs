fn main() {
    slint_build::compile("ui/main.slint").unwrap();

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/lanxfer.ico");
        res.set("ProductName", "Bilvro");
        res.set("FileDescription", "Direct Encrypted LAN File Transfer");
        res.set("LegalCopyright", "Bilvro");
        let _ = res.compile();
    }
}
