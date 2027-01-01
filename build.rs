fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/nautix.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/nautix.ico");
        res.set("ProductName", "Nautix");
        res.set("FileDescription", "Nautix File Manager");
        res.set("OriginalFilename", "nautix.exe");
        res.set("InternalName", "nautix");
        res.set("CompanyName", "Mimogu");
        res.set(
            "LegalCopyright",
            "Copyright (c) Mimogu. All rights reserved.",
        );
        if let Err(err) = res.compile() {
            panic!("failed to compile Windows resources: {err}");
        }
    }
}
