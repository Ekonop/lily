//! The silent toast naming a new song while Lily is out of sight.

use std::path::Path;

use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    core::{HSTRING, Result, h},
};

/// Shows a toast in place of the last one, so they never pile up. Blocks on
/// Windows, so never on the UI thread.
pub fn show(title: &str, artist: &str, cover: Option<&Path>) {
    if let Err(e) = try_show(&content(title, artist, cover)) {
        log::debug!("could not show the song toast: {e:?}");
    }
}

fn try_show(xml: &str) -> Result<()> {
    let document = XmlDocument::new()?;
    document.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&document)?;
    toast.SetTag(h!("song"))?;
    toast.SetGroup(h!("now-playing"))?;
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(super::APP_ID))?.Show(&toast)
}

/// Clicked, it opens `lily://show`, which a running Lily takes as a second launch.
fn content(title: &str, artist: &str, cover: Option<&Path>) -> String {
    let image = cover
        .and_then(|path| url::Url::from_file_path(path).ok())
        .map(|uri| {
            format!(
                r#"<image placement="appLogoOverride" src="{}"/>"#,
                escape(uri.as_str())
            )
        })
        .unwrap_or_default();
    format!(
        r#"<toast launch="lily://show" activationType="protocol"><visual><binding template="ToastGeneric">{image}<text>{}</text><text>{}</text></binding></visual><audio silent="true"/></toast>"#,
        escape(title),
        escape(artist)
    )
}

/// Text safe inside XML, dropping the control characters XML can't hold.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c.is_control() || matches!(c, '\u{FFFE}' | '\u{FFFF}') => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_what_youtube_names_hold() {
        assert_eq!(
            escape("Tom & Jerry's <\"Hits\">\u{1}\u{FFFF}"),
            "Tom &amp; Jerry&apos;s &lt;&quot;Hits&quot;&gt;"
        );
        let xml = content("A&B", "C", Some(Path::new(r"C:\Lily data\art\ab")));
        assert!(xml.contains("<text>A&amp;B</text><text>C</text>"));
        assert!(xml.contains(r#"src="file:///C:/Lily%20data/art/ab""#));
        assert!(!content("A", "B", None).contains("<image"));
    }
}
