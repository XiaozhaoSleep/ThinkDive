//! The names of the programs in the start menu, so that a model that only hears the user can say which of them to open.
use anyhow::{Context, Result};
use windows::Win32::Storage::EnhancedStorage::PKEY_Link_TargetParsingPath;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2, KF_FLAG_DEFAULT, SHGetKnownFolderItem, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
};
use windows::core::{Interface, PWSTR};

/// A question with choices takes 255 of them at most, and one of them is "none".
pub const MOST: usize = 254;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    pub name: String,
    pub id: String,
    pub executable: String,
}

pub fn programs() -> Result<Vec<String>> {
    Ok(only_names(&catalog(None)?))
}

pub fn registered_app(name: &str) -> Result<Option<App>> {
    Ok(installed_match(name, &catalog(Some(name))?).cloned())
}

fn catalog(requested: Option<&str>) -> Result<Vec<App>> {
    // the shell wants a thread of its own kind, and ours are of another one
    let requested = requested.map(normalized);
    let all = std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let all = entries(requested.as_deref());
        CoUninitialize();
        all
    });
    all.join().ok().context("读取开始菜单失败")?
}

pub fn normalized(value: &str) -> String {
    value.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

pub fn app_name(name: &str) -> &str {
    ["浏览器", "browser"].into_iter().find_map(|suffix| name.strip_suffix(suffix).filter(|n| !n.is_empty())).unwrap_or(name)
}

fn app_rank(full: &str, candidate: &str) -> Option<u8> {
    if full.is_empty() || full.len() > 128 { return None; }
    let wanted = app_name(full);
    let length = wanted.chars().count();
    let name = normalized(candidate);
    let words = || candidate.split(|c: char| !c.is_alphanumeric()).map(normalized);
    if name == full { Some(0) }
    else if name == wanted { Some(1) }
    else if length >= 3 && words().any(|w| w == wanted) { Some(2) }
    else if length >= 3 && words().any(|w| w.starts_with(wanted)) { Some(3) }
    else if length >= 4 && name.contains(wanted) { Some(4) }
    else { None }
}

fn installed_match<'a>(requested: &str, apps: &'a [App]) -> Option<&'a App> {
    let name = normalized(requested);
    let mut matches: Vec<_> = apps.iter().filter_map(|app| app_rank(&name, &app.name).map(|rank| (rank, app))).collect();
    matches.sort_by_key(|(rank, _)| *rank);
    match matches.as_slice() {
        [(best, _), (next, _), ..] if best == next => None,
        [(_, app), ..] => Some(*app),
        [] => None,
    }
}

/// Windows' launcher identity and executable, never a path supplied by the model.
unsafe fn entries(requested: Option<&str>) -> Result<Vec<App>> {
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let list: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let (mut out, mut next) = (vec![], [None]);
        // at the end it says "false", which is no error, and gives nothing
        while list.Next(&mut next, None).is_ok() {
            let Some(item) = next[0].take() else { break };
            let Ok(name) = item.GetDisplayName(SIGDN_NORMALDISPLAY).map(|p| take_string(p)) else { continue };
            let Ok(id) = item.GetDisplayName(SIGDN_PARENTRELATIVEPARSING).map(|p| take_string(p)) else { continue };
            if !is_program(&name, &id) || out.iter().any(|app: &App| app.id.eq_ignore_ascii_case(&id)) {
                continue;
            }
            let executable = if requested.is_some_and(|r| app_rank(r, &name).is_some()) {
                item.cast::<IShellItem2>().and_then(|i| i.GetString(&PKEY_Link_TargetParsingPath)).map(|p| take_string(p)).unwrap_or_default()
            } else {
                String::new()
            };
            out.push(App { name: name.trim().into(), id, executable });
        }
        Ok(out)
    }
}

/// Takes a Windows shell string allocated with CoTaskMemAlloc.
pub unsafe fn take_string(p: PWSTR) -> String {
    unsafe {
        if p.0.is_null() { return String::new(); }
        let s = String::from_utf16_lossy(p.as_wide());
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

fn is_program(name: &str, what: &str) -> bool {
    const PAPERS: [&str; 9] = [".html", ".htm", ".pdf", ".txt", ".chm", ".url", ".rtf", ".md", ".hlp"];
    const WORDS: [&str; 11] = ["uninstall", "卸载", "documentation", " docs", "manual", "readme", "release notes", "faq", " website", "用户手册", "帮助文档"];
    let (n, w) = (name.to_lowercase(), what.to_lowercase());
    !name.trim().is_empty() && !w.is_empty() && !w.starts_with("http") && !PAPERS.iter().any(|p| w.ends_with(p)) && !w.contains("unins") && !WORDS.iter().any(|p| n.contains(p))
}

fn only_names(apps: &[App]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for app in apps {
        if !out.iter().any(|n| n.eq_ignore_ascii_case(&app.name)) {
            out.push(app.name.clone());
            if out.len() == MOST { break; }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, id: &str) -> App { App { name: name.trim().into(), id: id.into(), executable: String::new() } }

    #[test]
    fn papers_and_uninstallers_are_no_programs() {
        let e = app;
        let all = vec![
            e("记事本", "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"), e("Google Chrome", "Chrome"), e("ChatGPT", "a"), e("ChatGPT ", "b"), e("Counter-Strike 2", "steam://rungameid/730"),
            e("获取帮助", "Microsoft.GetHelp_8wekyb3d8bbwe!App"), e("Node.js website", "https://nodejs.org/"), e("ReadMe", "{7C5A40EF}\\Afterburner\\Doc\\ReadMe.pdf"),
            e("卸载某输入法", "x"), e("三角洲行动", "{6D8}\\launcher.exe"), e("Uninstall Telegram", "unins000.exe"), e("用户手册 (PDF, English)", "a.pdf"),
        ];
        let apps: Vec<_> = all.into_iter().filter(|a| is_program(&a.name, &a.id)).collect();
        assert_eq!(only_names(&apps), ["记事本", "Google Chrome", "ChatGPT", "Counter-Strike 2", "获取帮助", "三角洲行动"]);
        assert_eq!(only_names(&(0..400).map(|i| e(&format!("程序 {i}"), "x")).collect::<Vec<_>>()).len(), MOST);
    }

    #[test]
    fn spoken_names_resolve_dynamically_without_app_specific_aliases() {
        let apps = ["Adobe Photoshop 2026", "Microsoft Visual Studio Code", "Microsoft Edge", "Ledger", "ego (lite)", "Office Tools", "Office Add-in"].map(|n| app(n, n));
        let matched = |name| installed_match(name, &apps).map(|a| a.name.as_str());
        assert_eq!(matched("Photoshop"), Some("Adobe Photoshop 2026"));
        assert_eq!(matched("Visual Studio Code"), Some("Microsoft Visual Studio Code"));
        assert_eq!(matched("edg 浏览器"), Some("Microsoft Edge"));
        assert_eq!(matched("ego browser"), Some("ego (lite)"));
        for name in ["PS", "Office", "一级欧浏览器", "\n"] {
            assert_eq!(matched(name), None, "never guess an ambiguous or unheard name: {name}");
        }
    }

    #[test]
    fn this_pc_has_some() {
        let all = programs().unwrap();
        // how many, not which ones: that is nobody's business
        println!("{} programs", all.len());
        assert!(!all.is_empty() && all.len() <= MOST);
    }
}
