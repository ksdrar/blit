#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: u8,
}

impl Color {
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const GRAY: Self = Self::rgb(128, 128, 128);
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);

    pub const fn rgb(red: u8, green: u8, blue: u8) -> Self {
        Self::rgba(red, green, blue, 255)
    }

    pub const fn rgba(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    /// parses `#RGB`, `#RGBA`, `#RRGGBB` or `#RRGGBBAA`; the leading `#` is optional
    pub fn from_hex_str(hex: &str) -> Option<Self> {
        let hex = hex.strip_prefix('#').unwrap_or(hex).as_bytes();
        let nibble = |byte: u8| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        };
        let byte = |index: usize| Some(nibble(hex[index])? << 4 | nibble(hex[index + 1])?);
        match hex.len() {
            3 => Some(Self::rgb(
                nibble(hex[0])? * 17,
                nibble(hex[1])? * 17,
                nibble(hex[2])? * 17,
            )),
            4 => Some(Self::rgba(
                nibble(hex[0])? * 17,
                nibble(hex[1])? * 17,
                nibble(hex[2])? * 17,
                nibble(hex[3])? * 17,
            )),
            6 => Some(Self::rgb(byte(0)?, byte(2)?, byte(4)?)),
            8 => Some(Self::rgba(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
            _ => None,
        }
    }

    /// returns a copy with the given alpha, where 0 is transparent and 255 is opaque
    pub const fn with_alpha(self, alpha: u8) -> Self {
        Self {
            red: self.red,
            green: self.green,
            blue: self.blue,
            alpha,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Color;

    #[test]
    fn from_hex_str_parses_supported_lengths() {
        assert_eq!(Color::from_hex_str("#f00"), Some(Color::rgb(255, 0, 0)));
        assert_eq!(Color::from_hex_str("0f08"), Some(Color::rgba(0, 255, 0, 136)));
        assert_eq!(Color::from_hex_str("#336699"), Some(Color::rgb(51, 102, 153)));
        assert_eq!(Color::from_hex_str("33669980"), Some(Color::rgba(51, 102, 153, 128)));
    }

    #[test]
    fn from_hex_str_rejects_invalid_input() {
        assert_eq!(Color::from_hex_str(""), None);
        assert_eq!(Color::from_hex_str("#12"), None);
        assert_eq!(Color::from_hex_str("#gg0000"), None);
        assert_eq!(Color::from_hex_str("#1122334455"), None);
    }

    #[test]
    fn with_alpha_only_changes_alpha() {
        let color = Color::rgb(12, 34, 56);
        assert_eq!(color.with_alpha(128), Color::rgba(12, 34, 56, 128));
        assert_eq!(color.alpha, 255);
    }
}
