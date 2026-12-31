fn main() {
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("ProductName", "Elevation Finder");
        resource.set("FileDescription", "Elevation Finder");
        resource
            .compile()
            .expect("embed the Windows application icon");
    }
}
