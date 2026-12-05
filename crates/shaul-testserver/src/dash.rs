//! Deterministic DASH VOD fixture routes.

use crate::route::Route;

/// Bytes in the fixture's initialization segment.
pub const INIT_LEN: u64 = 64;

/// Routes and entry path for a deterministic static DASH VOD fixture.
///
/// The manifest uses one `SegmentTemplate` with constant 4-second segments,
/// `startNumber="0"`, an initialization segment and `segment_count` media
/// segments of `segment_len` deterministic bytes each.
#[derive(Clone, Debug)]
pub struct DashVod {
    /// MPD path, for example `/dash/manifest.mpd`.
    pub path: String,
    /// MPD, initialization and segment routes.
    pub routes: Vec<Route>,
    prefix: String,
    segment_count: usize,
}

impl DashVod {
    /// Builds a VOD fixture under `prefix` (which must start with `/`).
    pub fn new(prefix: &str, segment_count: usize, segment_len: u64) -> Self {
        assert!(prefix.starts_with('/'), "fixture prefix must start with /");
        assert!(segment_count > 0, "fixture needs at least one segment");
        let prefix = prefix.trim_end_matches('/').to_string();
        let duration = segment_count * 4;
        let manifest = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static"
     mediaPresentationDuration="PT{duration}S" minBufferTime="PT1S">
  <Period id="p0" start="PT0S">
    <AdaptationSet mimeType="video/mp4" contentType="video" segmentAlignment="true">
      <SegmentTemplate timescale="1" duration="4" startNumber="0"
          initialization="init.mp4" media="seg$Number$.m4s"/>
      <Representation id="video" bandwidth="1000000" codecs="avc1.4d401f"
          width="640" height="360"/>
    </AdaptationSet>
  </Period>
</MPD>
"#
        );
        let mut routes = vec![
            Route::text(format!("{prefix}/manifest.mpd"), manifest)
                .content_type("application/dash+xml"),
            Route::new(format!("{prefix}/init.mp4"), INIT_LEN).seed(0xff),
        ];
        for index in 0..segment_count {
            routes.push(
                Route::new(format!("{prefix}/seg{index}.m4s"), segment_len).seed(index as u8),
            );
        }
        Self {
            path: format!("{prefix}/manifest.mpd"),
            routes,
            prefix,
            segment_count,
        }
    }

    /// Initialization segment path.
    pub fn init_path(&self) -> String {
        format!("{}/init.mp4", self.prefix)
    }

    /// Segment path for `index`.
    pub fn segment_path(&self, index: usize) -> String {
        assert!(index < self.segment_count, "segment index out of range");
        format!("{}/seg{index}.m4s", self.prefix)
    }

    /// Number of media segments.
    pub fn segment_count(&self) -> usize {
        self.segment_count
    }

    /// Expected size of the concatenated output.
    pub fn output_len(&self, segment_len: u64) -> u64 {
        INIT_LEN + segment_len * self.segment_count as u64
    }
}
