use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{
    Monitor, PhysicalPosition, PhysicalSize, Position, Size, WebviewWindow, WindowEvent,
};

const STATE_FILE: &str = "window-state.json";
const PREVIOUS_STATE_FILE: &str = "window-state.previous.json";
const SCHEMA_VERSION: u32 = 1;

const DEFAULT_LOGICAL_WIDTH: f64 = 1160.0;
const DEFAULT_LOGICAL_HEIGHT: f64 = 740.0;
const MIN_LOGICAL_WIDTH: f64 = 700.0;
const MIN_LOGICAL_HEIGHT: f64 = 480.0;
const DEFAULT_WORK_AREA_MARGIN_LOGICAL: f64 = 32.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkArea {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFrame {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SavedWindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedPlacement {
    pub x: i32,
    pub y: i32,
    pub inner_width: u32,
    pub inner_height: u32,
    pub maximized: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedState {
    schema_version: u32,
    window: SavedWindowState,
}

#[derive(Default)]
struct Tracker {
    current: Option<SavedWindowState>,
    dirty: bool,
}

pub struct WindowStateStore {
    root: PathBuf,
    io_lock: Mutex<()>,
    tracker: Mutex<Tracker>,
}

fn decode(bytes: &[u8]) -> Result<SavedWindowState, String> {
    let persisted: PersistedState =
        serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if persisted.schema_version != SCHEMA_VERSION {
        return Err(format!(
            "Unsupported window state schema version {}",
            persisted.schema_version
        ));
    }
    if persisted.window.width == 0 || persisted.window.height == 0 {
        return Err("Window dimensions must be non-zero".into());
    }
    Ok(persisted.window)
}

impl WindowStateStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            io_lock: Mutex::new(()),
            tracker: Mutex::new(Tracker::default()),
        }
    }

    pub fn load(&self) -> Option<SavedWindowState> {
        let _guard = self.io_lock.lock().unwrap();
        let current = self.root.join(STATE_FILE);
        let previous = self.root.join(PREVIOUS_STATE_FILE);
        for path in [&current, &previous] {
            if let Ok(bytes) = fs::read(path) {
                if let Ok(state) = decode(&bytes) {
                    return Some(state);
                }
            }
        }
        None
    }

    pub fn save(&self, state: SavedWindowState) -> Result<(), String> {
        let _guard = self.io_lock.lock().unwrap();
        let bytes = serde_json::to_vec(&PersistedState {
            schema_version: SCHEMA_VERSION,
            window: state,
        })
        .map_err(|error| error.to_string())?;
        crate::recovery::atomic_rotate_write(
            &self.root.join(STATE_FILE),
            &self.root.join(PREVIOUS_STATE_FILE),
            &bytes,
            |bytes| decode(bytes).map(|_| ()),
        )
    }

    fn seed(&self, state: SavedWindowState) {
        let mut tracker = self.tracker.lock().unwrap();
        tracker.current = Some(state);
        tracker.dirty = false;
    }

    fn record_floating(&self, x: i32, y: i32, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let next = SavedWindowState {
            x,
            y,
            width,
            height,
            maximized: false,
        };
        let mut tracker = self.tracker.lock().unwrap();
        if tracker.current != Some(next) {
            tracker.current = Some(next);
            tracker.dirty = true;
        }
    }

    fn record_maximized(&self) {
        let mut tracker = self.tracker.lock().unwrap();
        if let Some(mut state) = tracker.current {
            if !state.maximized {
                state.maximized = true;
                tracker.current = Some(state);
                tracker.dirty = true;
            }
        }
    }

    fn flush(&self) {
        let snapshot = {
            let mut tracker = self.tracker.lock().unwrap();
            if !tracker.dirty {
                return;
            }
            tracker.dirty = false;
            tracker.current
        };
        if let Some(state) = snapshot {
            let _ = self.save(state);
        }
    }
}

fn scaled_px(logical: f64, scale_factor: f64) -> u32 {
    let factor = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    (logical * factor).round().max(1.0) as u32
}

fn intersection_area(rect_x: i32, rect_y: i32, rect_w: u32, rect_h: u32, area: WorkArea) -> u64 {
    let left = i64::from(rect_x).max(i64::from(area.x));
    let top = i64::from(rect_y).max(i64::from(area.y));
    let right = (i64::from(rect_x) + i64::from(rect_w)).min(i64::from(area.x) + i64::from(area.width));
    let bottom = (i64::from(rect_y) + i64::from(rect_h)).min(i64::from(area.y) + i64::from(area.height));
    let overlap_w = (right - left).max(0) as u64;
    let overlap_h = (bottom - top).max(0) as u64;
    overlap_w.saturating_mul(overlap_h)
}

fn pick_monitor(saved: &SavedWindowState, monitors: &[WorkArea], fallback: WorkArea) -> WorkArea {
    monitors
        .iter()
        .copied()
        .map(|area| (intersection_area(saved.x, saved.y, saved.width, saved.height, area), area))
        .filter(|(overlap, _)| *overlap > 0)
        .max_by_key(|(overlap, _)| *overlap)
        .map(|(_, area)| area)
        .unwrap_or(fallback)
}

pub fn fit_default_placement(work: WorkArea, frame: WindowFrame) -> ResolvedPlacement {
    let scale_factor = work.scale_factor;
    let margin = scaled_px(DEFAULT_WORK_AREA_MARGIN_LOGICAL, scale_factor);
    let min_outer_w = scaled_px(MIN_LOGICAL_WIDTH, scale_factor)
        .saturating_add(frame.width)
        .min(work.width.max(1));
    let min_outer_h = scaled_px(MIN_LOGICAL_HEIGHT, scale_factor)
        .saturating_add(frame.height)
        .min(work.height.max(1));

    let desired_outer_w = scaled_px(DEFAULT_LOGICAL_WIDTH, scale_factor).saturating_add(frame.width);
    let desired_outer_h = scaled_px(DEFAULT_LOGICAL_HEIGHT, scale_factor).saturating_add(frame.height);

    let max_default_w = work
        .width
        .saturating_sub(margin.saturating_mul(2))
        .min((u64::from(work.width) * 85 / 100) as u32)
        .max(min_outer_w)
        .min(work.width.max(1));
    let max_default_h = work
        .height
        .saturating_sub(margin.saturating_mul(2))
        .min((u64::from(work.height) * 86 / 100) as u32)
        .max(min_outer_h)
        .min(work.height.max(1));

    let outer_w = desired_outer_w.clamp(min_outer_w, max_default_w);
    let outer_h = desired_outer_h.clamp(min_outer_h, max_default_h);

    let x = work.x + ((work.width.saturating_sub(outer_w)) / 2) as i32;
    let y = work.y + ((work.height.saturating_sub(outer_h)) / 2) as i32;

    ResolvedPlacement {
        x,
        y,
        inner_width: outer_w.saturating_sub(frame.width).max(1),
        inner_height: outer_h.saturating_sub(frame.height).max(1),
        maximized: false,
    }
}

pub fn clamp_saved_placement(
    saved: &SavedWindowState,
    monitors: &[WorkArea],
    fallback: WorkArea,
    frame: WindowFrame,
) -> ResolvedPlacement {
    let work = pick_monitor(saved, monitors, fallback);
    let scale_factor = work.scale_factor;
    let min_outer_w = scaled_px(MIN_LOGICAL_WIDTH, scale_factor)
        .saturating_add(frame.width)
        .min(work.width.max(1));
    let min_outer_h = scaled_px(MIN_LOGICAL_HEIGHT, scale_factor)
        .saturating_add(frame.height)
        .min(work.height.max(1));

    let outer_w = saved.width.clamp(min_outer_w, work.width.max(1));
    let outer_h = saved.height.clamp(min_outer_h, work.height.max(1));

    let max_x = work.x + work.width.saturating_sub(outer_w) as i32;
    let max_y = work.y + work.height.saturating_sub(outer_h) as i32;

    let x = saved.x.clamp(work.x, max_x);
    let y = saved.y.clamp(work.y, max_y);

    ResolvedPlacement {
        x,
        y,
        inner_width: outer_w.saturating_sub(frame.width).max(1),
        inner_height: outer_h.saturating_sub(frame.height).max(1),
        maximized: saved.maximized,
    }
}

fn work_area_of(monitor: &Monitor) -> WorkArea {
    let rect = monitor.work_area();
    WorkArea {
        x: rect.position.x,
        y: rect.position.y,
        width: rect.size.width,
        height: rect.size.height,
        scale_factor: monitor.scale_factor(),
    }
}

fn measure_frame(window: &WebviewWindow) -> WindowFrame {
    match (window.outer_size(), window.inner_size()) {
        (Ok(outer), Ok(inner)) => WindowFrame {
            width: outer.width.saturating_sub(inner.width),
            height: outer.height.saturating_sub(inner.height),
        },
        _ => WindowFrame::default(),
    }
}

fn snapshot_window(window: &WebviewWindow, store: &WindowStateStore) {
    if window.is_minimized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) {
        return;
    }
    if window.is_maximized().unwrap_or(false) {
        store.record_maximized();
        return;
    }
    if let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) {
        store.record_floating(pos.x, pos.y, size.width, size.height);
    }
}

pub fn install(window: WebviewWindow, data_root: PathBuf) {
    let store = Arc::new(WindowStateStore::new(data_root));

    let active_monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());

    if let Some(monitor) = active_monitor {
        let fallback = work_area_of(&monitor);
        if fallback.width > 0 && fallback.height > 0 {
            let monitors: Vec<WorkArea> = window
                .available_monitors()
                .unwrap_or_default()
                .iter()
                .map(work_area_of)
                .filter(|area| area.width > 0 && area.height > 0)
                .collect();
            let frame = measure_frame(&window);

            let placement = match store.load() {
                Some(saved) => clamp_saved_placement(&saved, &monitors, fallback, frame),
                None => fit_default_placement(fallback, frame),
            };

            let _ = window.set_position(Position::Physical(PhysicalPosition::new(
                placement.x,
                placement.y,
            )));
            let _ = window.set_size(Size::Physical(PhysicalSize::new(
                placement.inner_width,
                placement.inner_height,
            )));
            let _ = window.set_position(Position::Physical(PhysicalPosition::new(
                placement.x,
                placement.y,
            )));
            store.seed(SavedWindowState {
                x: placement.x,
                y: placement.y,
                width: placement.inner_width.saturating_add(frame.width),
                height: placement.inner_height.saturating_add(frame.height),
                maximized: placement.maximized,
            });
            if placement.maximized {
                let _ = window.maximize();
            }
        }
    }

    let event_window = window.clone();
    let event_store = Arc::clone(&store);
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
            snapshot_window(&event_window, &event_store);
        }
        WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed => {
            snapshot_window(&event_window, &event_store);
            event_store.flush();
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn default_placement_fits_and_centers_on_compact_hidpi_screen() {
        // 1536x824 logical work area at 150% DPI -> 2304x1236 physical pixels.
        let work = WorkArea {
            x: 0,
            y: 0,
            width: 2304,
            height: 1236,
            scale_factor: 1.5,
        };
        let frame = WindowFrame {
            width: 24,
            height: 58,
        };
        let placement = fit_default_placement(work, frame);
        let outer_w = placement.inner_width + frame.width;
        let outer_h = placement.inner_height + frame.height;

        assert!(!placement.maximized);
        assert!(placement.x >= work.x);
        assert!(placement.y >= work.y);
        assert!(placement.x + outer_w as i32 <= work.x + work.width as i32);
        assert!(placement.y + outer_h as i32 <= work.y + work.height as i32);
        // Comfortably smaller than full work area height so titlebar has breathing room.
        assert!(placement.y >= 40);
    }

    #[test]
    fn saved_offscreen_window_is_clamped_back_into_work_area() {
        let primary = WorkArea {
            x: 0,
            y: 0,
            width: 2304,
            height: 1236,
            scale_factor: 1.5,
        };
        let frame = WindowFrame {
            width: 24,
            height: 58,
        };
        let offscreen = SavedWindowState {
            x: 194,
            y: -37,
            width: 2062,
            height: 1382,
            maximized: false,
        };

        let placement = clamp_saved_placement(&offscreen, &[primary], primary, frame);
        let outer_h = placement.inner_height + frame.height;

        assert!(placement.y >= 0);
        assert!(placement.y + outer_h as i32 <= primary.height as i32);
    }

    #[test]
    fn saved_window_on_secondary_monitor_with_negative_coords_stays_there() {
        let primary = WorkArea {
            x: 0,
            y: 0,
            width: 1536,
            height: 824,
            scale_factor: 1.5,
        };
        let secondary = WorkArea {
            x: -694,
            y: -1728,
            width: 1920,
            height: 1040,
            scale_factor: 1.0,
        };
        let saved = SavedWindowState {
            x: -500,
            y: -1600,
            width: 1000,
            height: 700,
            maximized: false,
        };

        let placement =
            clamp_saved_placement(&saved, &[primary, secondary], primary, WindowFrame::default());
        assert_eq!(placement.x, -500);
        assert_eq!(placement.y, -1600);
        assert_eq!(placement.inner_width, 1000);
        assert_eq!(placement.inner_height, 700);
    }

    #[test]
    fn disconnected_monitor_falls_back_to_primary_work_area() {
        let primary = WorkArea {
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
            scale_factor: 1.0,
        };
        let stale = SavedWindowState {
            x: 2400,
            y: 100,
            width: 1100,
            height: 720,
            maximized: true,
        };

        let placement =
            clamp_saved_placement(&stale, &[primary], primary, WindowFrame::default());
        assert!(placement.x >= 0);
        assert!(placement.x + placement.inner_width as i32 <= primary.width as i32);
        assert!(placement.maximized);
    }

    #[test]
    fn store_persists_and_recovers_from_previous_backup() {
        let dir = tempdir().unwrap();
        let store = WindowStateStore::new(dir.path().to_path_buf());
        let first = SavedWindowState {
            x: 120,
            y: 80,
            width: 1120,
            height: 700,
            maximized: false,
        };
        let second = SavedWindowState {
            x: 200,
            y: 120,
            width: 1040,
            height: 680,
            maximized: true,
        };

        store.save(first).unwrap();
        assert_eq!(store.load(), Some(first));
        store.save(second).unwrap();
        assert_eq!(store.load(), Some(second));

        // Corrupt primary file; store should fall back to previous valid snapshot.
        fs::write(dir.path().join(STATE_FILE), b"{not valid json").unwrap();
        assert_eq!(store.load(), Some(first));
    }
}
