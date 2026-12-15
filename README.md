![Virtual Folder：把不同目录里的图片、代码和文档引用到同一个虚拟工作区，原文件留在原处](docs/assets/concept.webp)

# NKG Virtual Folder

把不同项目的文件和目录归到同一个虚拟工作区，原件留在原处。默认四窗并排，支持拖动标签分屏、跨目录搜索和磁盘占用分析。

## 安装与使用

在 Windows x64 上安装 Rust MSVC 工具链和 Visual Studio C++ Build Tools，在仓库根目录运行：

```powershell
cargo run --release
```

以后可直接打开 `target/release/nkg-virtual-folder.exe`。后台访问受保护目录时会请求管理员权限，拒绝后仍可浏览普通目录。

- 在虚拟面板点「文件夹＋」，将文件拖进去建立引用。移除引用不会删除原件。
- 拖到真实目录时默认复制，按住 `Shift` 则移动。删除真实文件会影响磁盘上的原件。
- 面板里的放大镜搜索当前目录，顶栏的放大镜搜索整台电脑。
