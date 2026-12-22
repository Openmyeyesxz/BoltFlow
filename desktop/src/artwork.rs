//! 保留 GPUI Kit 的组件资源，按需追加下载界面使用的 Lucide 图标。
use gpui_kit::{AssetSource, SharedString, assets};
use std::borrow::Cow;

// GPUI Kit Assets 1.0.0 的原生子集接口直接借用静态 SVG，不另建运行时图标缓存。
assets::icon_assets!(
    DownloadIcons,
    [
        Activity,
        AppWindow,
        ArrowDownToLine,
        ArrowUpToLine,
        Cable,
        Clipboard,
        ClipboardPaste,
        Clock3,
        Disc3,
        FileArchive,
        FileDown,
        FileImage,
        FileSearch,
        Film,
        FolderTree,
        Gauge,
        GripVertical,
        Languages,
        Layers,
        Link,
        ListFilter,
        ListPlus,
        Logs,
        Magnet,
        Monitor,
        Music,
        PanelsTopLeft,
        Power,
        RotateCcw,
        Server,
        SlidersHorizontal,
        SquareCheck,
        Trash,
        Waypoints,
        X,
    ]
);

pub(crate) struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = DownloadIcons.load(path)? {
            return Ok(Some(bytes));
        }
        assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        let mut paths = assets::Assets.list(path)?;
        paths.extend(DownloadIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}
