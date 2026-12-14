//! Text that has to fit a narrow pane: what to keep of a string when the room is short.

/// The width of one character of the sidebar's small text, in points.
const SMALL_CHAR_WIDTH: f32 = 6.5;

/// What a cluster row spends beside its second line's text: padding, the status dot and gaps.
const ROW_CHROME: f32 = 90.;

/// The fewest characters a cut address keeps: enough for the start of the host and the port.
const MIN_ADDRESS_CHARS: usize = 8;

/// How many characters of a cluster row's second line (its address) fit a sidebar `width` wide.
pub(super) fn sidebar_subtitle_chars(width: f32) -> usize {
    (((width - ROW_CHROME) / SMALL_CHAR_WIDTH).floor().max(0.) as usize).max(MIN_ADDRESS_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sidebar_width_decides_how_much_of_an_address_shows() {
        // The narrowest sidebar still keeps room for a host start and a port.
        assert_eq!(sidebar_subtitle_chars(140.), MIN_ADDRESS_CHARS);
        assert_eq!(sidebar_subtitle_chars(0.), MIN_ADDRESS_CHARS);
        assert_eq!(sidebar_subtitle_chars(200.), 16);
        assert!(sidebar_subtitle_chars(420.) > sidebar_subtitle_chars(200.));
    }
}
