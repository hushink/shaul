#![no_main]

use libfuzzer_sys::fuzz_target;
use url::Url;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let base = Url::parse("https://example.com/media/manifest.mpd").unwrap();
    let _ = shaul_dash::DashManifest::parse(&base, text);
});
