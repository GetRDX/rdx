//! The device list as it is drawn while its checks are under way: one row for each device,
//! each in its columns. The finished list is `list_text`.
use crate::discovery::Device;

const HEADINGS: [&str; 5] = ["NAME", "STATUS", "JOIN TARGET", "ADDRESS", "LAST SEEN"];
/// The widest a column grows, so that one long name cannot push the others off the screen.
const MAX_WIDTH: usize = 256;

/// One device as the table says it.
pub struct Row {
    pub columns: [String; 5],
}

impl Row {
    /// The row of `device`, under the name given to it on this computer when it has one.
    pub fn named(device: &Device, names: &rdx_devices::device_names::DeviceNames) -> Self {
        let mut row = Self::of(device);
        row.columns[0] = names.shown(&device.id, &device.name).to_owned();
        row
    }

    pub fn of(device: &Device) -> Self {
        let address = device.addresses.first().map(String::as_str);
        let columns = [
            device.name.as_str(),
            device.status.label(),
            device.join_target.as_deref().unwrap_or("Unavailable"),
            address.unwrap_or("Unavailable"),
            device.last_seen_shown().unwrap_or("Unknown"),
        ];
        Self {
            columns: columns.map(str::to_owned),
        }
    }
}

/// The heading line and each row's line.
pub fn lines(rows: &[Row]) -> Vec<String> {
    let mut widths = HEADINGS.map(str::len);
    for row in rows {
        for (width, column) in widths.iter_mut().zip(&row.columns) {
            *width = (*width).max(column.len());
        }
    }
    let widths = widths.map(|width| width.min(MAX_WIDTH));
    let line = |columns: [&str; 5]| {
        let cells = columns.iter().zip(widths);
        let cells: Vec<_> = cells
            .map(|(column, width)| format!("{column:<width$}"))
            .collect();
        cells.join(" ")
    };
    let mut lines = vec![line(HEADINGS)];
    for row in rows {
        lines.push(line(row.columns.each_ref().map(String::as_str)));
    }
    lines
}
