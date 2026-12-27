//! 把 assets/app.ico 嵌入为可执行文件的图标。失败时只给出警告，不影响构建。

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=嵌入应用图标失败（不影响功能）: {e}");
        }
    }
}
