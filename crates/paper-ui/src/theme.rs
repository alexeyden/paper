use crate::wire::Color;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub background: Color,
    pub paper: Color,
    pub ink: Color,
    pub muted: Color,
    pub rule: Color,
    pub code_paper: Color,
    pub accent: Color,
    pub visited_link: Color,
    pub user_paper: Color,
    pub scrollbar: Color,
    pub warn: Color,
    pub error: Color,
    pub shadow: Color,
}

impl Theme {
    pub const LIGHT: Self = Self {
        background: [224, 216, 200, 255],
        paper: [250, 245, 232, 255],
        ink: [47, 41, 34, 255],
        muted: [105, 91, 74, 255],
        rule: [206, 194, 172, 255],
        code_paper: [238, 230, 211, 255],
        accent: [53, 99, 94, 255],
        visited_link: [105, 65, 139, 255],
        user_paper: [216, 233, 225, 255],
        scrollbar: [161, 147, 128, 255],
        warn: [131, 80, 32, 255],
        error: [154, 48, 47, 255],
        shadow: [62, 43, 24, 27],
    };

    pub const DARK: Self = Self {
        background: [24, 23, 22, 255],
        paper: [38, 36, 33, 255],
        ink: [235, 222, 201, 255],
        muted: [177, 161, 142, 255],
        rule: [83, 74, 65, 255],
        code_paper: [48, 44, 40, 255],
        accent: [135, 199, 184, 255],
        visited_link: [198, 162, 229, 255],
        user_paper: [43, 66, 59, 255],
        scrollbar: [128, 115, 101, 255],
        warn: [238, 187, 123, 255],
        error: [251, 155, 147, 255],
        shadow: [0, 0, 0, 38],
    };
}
