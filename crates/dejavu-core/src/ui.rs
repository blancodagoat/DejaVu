//! Pure tray/UI decisions (port of the SystemTheme.cs registry rule).

/// A registry value as the theme read sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegVal {
    Dword(u32),
    /// Present with a type other than REG_DWORD.
    Other,
}

/// `SystemUsesLightTheme` to "the taskbar is light". Absent, the wrong type, or a read
/// error (`None`) means the default light theme.
pub fn light_from_reg(v: Option<RegVal>) -> bool {
    !matches!(v, Some(RegVal::Dword(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_rule() {
        assert!(light_from_reg(None));
        assert!(!light_from_reg(Some(RegVal::Dword(0))));
        assert!(light_from_reg(Some(RegVal::Dword(5))));
        assert!(light_from_reg(Some(RegVal::Other)));
    }
}
