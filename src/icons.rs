fastframe_icons::icons! {
    /// Minimal embedded SVG icons for the floating HUD.
    pub enum Icon {
        prefix: "fastpdf-icon-",
        directory: "../assets/icons/",
        Open => "folder-open",
        Grid => "layout-grid",
        Hand => "hand",
        Pen => lucide "pencil",
        Highlighter => "highlighter",
        Eraser => "eraser",
        Undo => "undo",
        Export => "file-down",
        ZoomIn => lucide "plus",
        ZoomOut => lucide "minus",
        Fullscreen => lucide "maximize-2",
        ExitFullscreen => lucide "minimize-2",
        Close => lucide "x",
    }
}
