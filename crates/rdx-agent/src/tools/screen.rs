//! `screenshot` and `wait_for_screen`.

use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::picture::{self, Print, Rect};
use super::view::{Region, Seen, View};
use super::{Content, ToolOutput, ToolResult, Tools};
use crate::driver::Frame;

const DEFAULT_MAX_EDGE: u32 = 1280;
const MAX_EDGE_RANGE: std::ops::RangeInclusive<u32> = 64..=4096;
const DEFAULT_WAIT: Duration = Duration::from_millis(5000);
const LONGEST_WAIT: Duration = Duration::from_millis(30_000);
/// A screen counts as stable once nothing changed for this long.
const STABLE_FOR: Duration = Duration::from_millis(500);
/// How long an action's own screenshot waits for the picture that shows the action. A
/// host sends nothing while its screen is still, so the newest picture is taken after it.
const SETTLE_AFTER_ACTION: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Format {
    #[default]
    Png,
    Jpeg,
}

/// What a screenshot is made as: what its call named, else the defaults the schema gives.
/// Nothing carries over from an earlier call, and an action's own is the default.
#[derive(Clone, Copy, Debug)]
struct ShotSettings {
    max_edge: u32,
    format: Format,
}

impl Default for ShotSettings {
    fn default() -> Self {
        Self {
            max_edge: DEFAULT_MAX_EDGE,
            format: Format::Png,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScreenshotArgs {
    max_edge: Option<u32>,
    region: Option<Region>,
    format: Option<Format>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Until {
    Change,
    Stable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitArgs {
    until: Until,
    region: Option<Region>,
    timeout_ms: Option<u64>,
}

impl Tools {
    fn current_frame(&self) -> Result<Frame, String> {
        let frame = self
            .driver
            .frame()
            .map_err(|error| error.message)?
            .ok_or("No picture has arrived from the host yet; connect, then try again.")?;
        picture::check(&frame)?;
        Ok(frame)
    }

    /// The view points are read in: the last screenshot returned, else the picture itself.
    pub(super) fn current_view(&self) -> Result<View, String> {
        if let Some(seen) = self.seen {
            return Ok(seen.last);
        }
        let frame = self.current_frame()?;
        Ok(View::whole(frame.width, frame.height))
    }

    /// The view regions are read in: the last full screenshot, else the picture itself.
    fn full_view(&self, frame: &Frame) -> View {
        self.seen
            .map_or_else(|| View::whole(frame.width, frame.height), |seen| seen.full)
    }

    /// The picture pixels `region` covers, or the whole of `frame`.
    fn area(&self, frame: &Frame, region: Option<Region>) -> Result<Rect, String> {
        let Some(region) = region else {
            return Ok(Rect::whole(frame.width, frame.height));
        };
        let view = self.full_view(frame);
        if (view.picture_width, view.picture_height) != (frame.width, frame.height) {
            return Err(
                "The picture changed size since the last full screenshot; take a \
                        screenshot without a region first."
                    .into(),
            );
        }
        view.to_picture(region)
    }

    pub(super) fn screenshot(&mut self, args: ScreenshotArgs) -> ToolResult {
        let max_edge = args.max_edge.unwrap_or(DEFAULT_MAX_EDGE);
        if !MAX_EDGE_RANGE.contains(&max_edge) {
            return Err(format!(
                "max_edge is from {} to {} pixels",
                MAX_EDGE_RANGE.start(),
                MAX_EDGE_RANGE.end()
            ));
        }
        let format = args.format.unwrap_or_default();
        let frame = self.current_frame()?;
        let rect = self.area(&frame, args.region)?;
        self.capture(&frame, rect, ShotSettings { max_edge, format })
    }

    /// The screenshot an action appends: the whole picture as it is once the action shows.
    pub(super) fn fresh_screenshot(&mut self, before_id: u64) -> ToolResult {
        let frame = match self
            .driver
            .wait_frame(before_id, SETTLE_AFTER_ACTION)
            .map_err(|error| error.message)?
        {
            Some(frame) => {
                picture::check(&frame)?;
                frame
            }
            None => self.current_frame()?,
        };
        let whole = Rect::whole(frame.width, frame.height);
        self.capture(&frame, whole, ShotSettings::default())
    }

    fn capture(&mut self, frame: &Frame, rect: Rect, settings: ShotSettings) -> ToolResult {
        let image = picture::scaled(frame, rect, settings.max_edge);
        let (data, mime_type) = match settings.format {
            Format::Png => (picture::png(&image)?, "image/png"),
            Format::Jpeg => (picture::jpeg(&image)?, "image/jpeg"),
        };
        let size = (image.width, image.height);
        let picture_size = (frame.width, frame.height);
        let last = View::of(rect, size, picture_size);
        let full = if rect == Rect::whole(frame.width, frame.height) {
            last
        } else {
            self.full_view(frame)
        };
        self.seen = Some(Seen { full, last });
        let described = json!({
            "width": image.width,
            "height": image.height,
            "picture_width": frame.width,
            "picture_height": frame.height,
            "frame_id": frame.id,
        });
        Ok(ToolOutput {
            content: vec![
                Content::Image { data, mime_type },
                Content::Text(described.to_string()),
            ],
            is_error: false,
        })
    }

    pub(super) fn wait_for_screen(&mut self, args: WaitArgs) -> ToolResult {
        let timeout = args.timeout_ms.map_or(DEFAULT_WAIT, Duration::from_millis);
        if timeout > LONGEST_WAIT {
            return Err(format!(
                "timeout_ms is at most {}",
                LONGEST_WAIT.as_millis()
            ));
        }
        // The picture the wait starts from counts toward its time: a headed window takes a
        // while to hand one over.
        let deadline = self.pacer.now() + timeout;
        let baseline = self.current_frame()?;
        let rect = self.area(&baseline, args.region)?;
        let mut watch = Watch {
            rect,
            reference: picture::print(&baseline, rect),
            last_id: baseline.id,
        };
        let happened = match args.until {
            Until::Change => self.wait_for_change(&mut watch, deadline)?,
            Until::Stable => self.wait_for_stable(&mut watch, deadline)?,
        };
        Ok(ToolOutput::json(&json!({
            "happened": happened,
            "frame_id": watch.last_id,
        })))
    }

    fn wait_for_change(&self, watch: &mut Watch, deadline: Duration) -> Result<bool, String> {
        while let Some(left) = deadline
            .checked_sub(self.pacer.now())
            .filter(|d| !d.is_zero())
        {
            if let Some(frame) = self.next_frame(watch, left)? {
                if watch.changed(&frame) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn wait_for_stable(&self, watch: &mut Watch, deadline: Duration) -> Result<bool, String> {
        let mut since = self.pacer.now();
        loop {
            let now = self.pacer.now();
            if now >= since + STABLE_FOR {
                return Ok(true);
            }
            if now >= deadline {
                return Ok(false);
            }
            let left = (since + STABLE_FOR - now).min(deadline - now);
            if let Some(frame) = self.next_frame(watch, left)? {
                if watch.changed(&frame) {
                    since = self.pacer.now();
                }
            }
        }
    }

    /// The first picture after the one `watch` saw last, within `left`.
    fn next_frame(&self, watch: &Watch, left: Duration) -> Result<Option<Frame>, String> {
        self.driver
            .wait_frame(watch.last_id, left)
            .map_err(|error| error.message)
    }
}

/// What a wait compares each new picture with.
struct Watch {
    rect: Rect,
    reference: Print,
    last_id: u64,
}

impl Watch {
    /// Whether `frame` differs from the reference, which then becomes `frame`. A picture of
    /// another size, or one that cannot be read, counts as a change.
    fn changed(&mut self, frame: &Frame) -> bool {
        self.last_id = self.last_id.max(frame.id);
        let fits = picture::check(frame).is_ok()
            && self.rect.x + self.rect.width <= frame.width
            && self.rect.y + self.rect.height <= frame.height;
        if !fits {
            return true;
        }
        let print = picture::print(frame, self.rect);
        if picture::differs(&self.reference, &print) {
            self.reference = print;
            return true;
        }
        false
    }
}
