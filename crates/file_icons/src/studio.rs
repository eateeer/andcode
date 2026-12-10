use gpui::{App, SharedString};
use language_core::SymbolKind;
use std::path::Path;
use theme::{ActiveTheme, GlobalTheme, STUDIO_ICON_THEME_NAME};

/// Respect an explicitly selected third-party or Zed icon theme.
pub fn active(cx: &App) -> bool {
    GlobalTheme::icon_theme(cx).name == STUDIO_ICON_THEME_NAME
}

/// Resolve decorations against the same palette as the Studio file icon theme.
pub fn asset_path(asset: &str, cx: &App) -> SharedString {
    theme::studio_icon_path(asset, cx.theme().appearance())
}

/// The Kotlin plugin supplies composite declaration icons with the language badge built in.
pub fn symbol_icon(kind: SymbolKind, path: &Path, cx: &App) -> SharedString {
    let kotlin = path
        .extension()
        .is_some_and(|ext| ext == "kt" || ext == "kts");
    use SymbolKind::*;
    let asset = match kind {
        Class if kotlin => "kotlin/classKotlin",
        Interface if kotlin => "kotlin/interfaceKotlin",
        Enum if kotlin => "kotlin/enumKotlin",
        Object if kotlin => "kotlin/objectKotlin",
        Function | Method if kotlin => "kotlin/functionKotlin",
        Class | Object => "platform/nodes/class",
        Struct => "platform/nodes/record",
        Enum => "platform/nodes/enum",
        Interface => "platform/nodes/interface",
        Method | Operator => "platform/nodes/method",
        Constructor => "platform/nodes/constructor",
        Function => "platform/nodes/function",
        Field => "platform/nodes/field",
        Variable => "platform/nodes/variable",
        Constant | EnumMember => "platform/nodes/constant",
        Key | Property => "platform/nodes/property",
        Module => "platform/nodes/module",
        Namespace | Package => "platform/nodes/package",
        File => "platform/fileTypes/text",
        TypeParameter => "platform/nodes/type",
        _ => "platform/nodes/unknown",
    };
    asset_path(asset, cx)
}

/// Recognize conventional Gradle source sets without turning unrelated folders named java into packages.
pub(super) fn source_directory(path: &Path) -> Option<&'static str> {
    for root in path.ancestors() {
        let Some(source_set) = root.parent() else {
            continue;
        };
        if !source_set.parent().is_some_and(|src| src.ends_with("src")) {
            continue;
        }
        let is_test = source_set
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("test") || name.starts_with("androidTest"));
        return match root.file_name()?.to_str()? {
            "java" | "kotlin" if root != path => Some("platform/nodes/package"),
            "java" | "kotlin" if is_test => Some("platform/nodes/testRoot"),
            "java" | "kotlin" => Some("platform/nodes/sourceRoot"),
            "res" | "resources" | "assets" if root == path => Some(if is_test {
                "platform/nodes/testResourcesRoot"
            } else {
                "platform/nodes/resourcesRoot"
            }),
            _ => None,
        };
    }
    None
}
