//! Deterministic HLS VOD fixture routes.

use crate::route::Route;

/// Routes and entry path for a deterministic HLS VOD fixture.
///
/// The master playlist selects one variant; the media playlist lists
/// `segment_count` segments of `segment_len` deterministic bytes each.
#[derive(Clone, Debug)]
pub struct HlsVod {
    /// Master playlist path, for example `/hls/master.m3u8`.
    pub path: String,
    /// Master playlist, media playlist and segment routes.
    pub routes: Vec<Route>,
    prefix: String,
    segment_count: usize,
}

impl HlsVod {
    /// Builds a VOD fixture under `prefix` (which must start with `/`).
    pub fn new(prefix: &str, segment_count: usize, segment_len: u64) -> Self {
        assert!(prefix.starts_with('/'), "fixture prefix must start with /");
        assert!(segment_count > 0, "fixture needs at least one segment");
        let prefix = prefix.trim_end_matches('/').to_string();
        let master = String::from(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360\nmedia.m3u8\n",
        );
        let mut media = String::from(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n",
        );
        for index in 0..segment_count {
            media.push_str(&format!("#EXTINF:4.0,\nseg{index}.ts\n"));
        }
        media.push_str("#EXT-X-ENDLIST\n");

        let mut routes = vec![
            Route::text(format!("{prefix}/master.m3u8"), master)
                .content_type("application/vnd.apple.mpegurl"),
            Route::text(format!("{prefix}/media.m3u8"), media)
                .content_type("application/vnd.apple.mpegurl"),
        ];
        for index in 0..segment_count {
            routes
                .push(Route::new(format!("{prefix}/seg{index}.ts"), segment_len).seed(index as u8));
        }
        Self {
            path: format!("{prefix}/master.m3u8"),
            routes,
            prefix,
            segment_count,
        }
    }

    /// Media playlist path.
    pub fn media_path(&self) -> String {
        format!("{}/media.m3u8", self.prefix)
    }

    /// Segment path for `index`.
    pub fn segment_path(&self, index: usize) -> String {
        assert!(index < self.segment_count, "segment index out of range");
        format!("{}/seg{index}.ts", self.prefix)
    }

    /// Number of media segments.
    pub fn segment_count(&self) -> usize {
        self.segment_count
    }
}
