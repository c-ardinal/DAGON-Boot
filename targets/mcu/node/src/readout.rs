//! How a measuring build shows its values on a board with no debug probe:
//! as decimal digit groups blinked on the board's `[boot] led` light.

/// Seconds after the node starts at which a board with no debug probe
/// starts blinking the longest section on its `[boot] led` light: the time
/// the user has to drive the node first.
pub const READOUT_AFTER_S: u64 = 180;

/// `n` as blink groups: its decimal digits, most significant first, 10
/// for a 0 (a group of no blinks would not be seen); the groups are the
/// first `len` of the array.
pub fn digits(mut n: u32) -> ([u8; 10], usize) {
    let mut out = [0u8; 10];
    let mut len = 0;
    loop {
        let d = (n % 10) as u8;
        out[len] = if d == 0 { 10 } else { d };
        len += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out[..len].reverse();
    (out, len)
}
