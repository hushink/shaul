#![no_main]

use libfuzzer_sys::fuzz_target;
use url::Url;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let base = Url::parse("https://example.com/media/master.m3u8").unwrap();
    let _ = shaul_hls::playlist::Playlist::parse(&base, text);
});
