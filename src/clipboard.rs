//! What a copied capture offers on the clipboard.
//!
//! An image goes on the clipboard as a PNG and as the file it is kept in, so
//! a paste into an image editor or a chat gets the picture and a paste into a
//! file manager gets a file.

use std::path::Path;

pub const PNG: &str = "image/png";
pub const URI_LIST: &str = "text/uri-list";
pub const GNOME_FILES: &str = "x-special/gnome-copied-files";

/// The MIME types and their contents for a capture encoded as `png` and kept
/// at `file`, in order of preference.
pub fn offers(png: Vec<u8>, file: &Path) -> Vec<(&'static str, Vec<u8>)> {
    let uri = file_uri(file);
    vec![
        (PNG, png),
        (URI_LIST, format!("{uri}\r\n").into_bytes()),
        (GNOME_FILES, format!("copy\n{uri}").into_bytes()),
    ]
}

/// `path` as a `file://` URI, with every byte outside the unreserved set and
/// `/` percent-encoded.
pub fn file_uri(path: &Path) -> String {
    use std::fmt::Write;
    use std::os::unix::ffi::OsStrExt;

    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            write!(uri, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_capture_is_offered_as_an_image_and_as_a_file() {
        let offered = offers(vec![1, 2, 3], Path::new("/tmp/shot.png"));
        let types: Vec<_> = offered.iter().map(|(mime, _)| *mime).collect();
        assert_eq!(types, [PNG, URI_LIST, GNOME_FILES]);
        assert_eq!(offered[0].1, [1, 2, 3]);
        assert_eq!(offered[1].1, b"file:///tmp/shot.png\r\n");
        assert_eq!(offered[2].1, b"copy\nfile:///tmp/shot.png");
    }

    #[test]
    fn a_file_uri_escapes_what_a_uri_cannot_hold() {
        assert_eq!(
            file_uri(&PathBuf::from("/home/me/My Shots/100%_ñ#1.png")),
            "file:///home/me/My%20Shots/100%25_%C3%B1%231.png"
        );
        assert_eq!(file_uri(Path::new("/a-b_c.d~e/f")), "file:///a-b_c.d~e/f");
    }
}
