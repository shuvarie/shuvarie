//! The built-in palettes, defined in code and never serialized.

use super::*;

impl ThemeColors {
    /// The built-in Faerun palette — the default theme, defined in code and
    /// never serialized.
    pub const fn faerun() -> Self {
        Self {
            bg: (18, 18, 22),
            surface: (28, 28, 34),
            surface_focused: (38, 38, 46),
            overlay: (34, 34, 42),
            accent: (212, 175, 95),
            accent_bg: (52, 48, 42),
            selection: (78, 60, 28),
            text: (224, 216, 196),
            text_dim: (128, 120, 104),
            text_muted: (92, 86, 74),
            prompt_bg: (44, 38, 30),
            running_bg: (38, 38, 46),
            success_bg: (26, 40, 30),
            warning_bg: (45, 37, 23),
            error_bg: (46, 26, 24),
            diff_add_bg: (34, 58, 42),
            diff_add_emph_bg: (50, 84, 58),
            diff_del_bg: (62, 34, 30),
            diff_del_emph_bg: (94, 50, 44),
            success: (138, 146, 90),
            warning: (192, 152, 72),
            error: (186, 88, 72),
            code_keyword: (212, 175, 95),
            code_string: (160, 176, 118),
            code_type: (148, 160, 204),
            code_function: (176, 158, 122),
        }
    }

    /// The built-in Faerun palette's light variant — parchment and warm
    /// amber, defined in code and never serialized.
    pub const fn faerun_light() -> Self {
        Self {
            bg: (247, 243, 234),
            surface: (239, 233, 220),
            surface_focused: (231, 223, 207),
            overlay: (250, 247, 240),
            accent: (160, 94, 3),
            accent_bg: (245, 227, 192),
            selection: (240, 224, 184),
            text: (47, 42, 36),
            text_dim: (107, 99, 87),
            text_muted: (138, 129, 116),
            prompt_bg: (238, 231, 216),
            running_bg: (228, 236, 220),
            success_bg: (217, 234, 211),
            warning_bg: (247, 232, 195),
            error_bg: (246, 215, 211),
            diff_add_bg: (220, 240, 216),
            diff_add_emph_bg: (191, 230, 184),
            diff_del_bg: (248, 220, 216),
            diff_del_emph_bg: (245, 192, 186),
            success: (61, 122, 55),
            warning: (163, 98, 10),
            error: (168, 50, 50),
            code_keyword: (160, 94, 3),
            code_string: (92, 124, 58),
            code_type: (58, 88, 131),
            code_function: (140, 94, 40),
        }
    }

    /// The built-in Tokyo Night night palette, defined in code and never
    /// serialized.
    pub const fn tokyo_night_night() -> Self {
        Self {
            bg: (26, 27, 38),
            surface: (33, 36, 51),
            surface_focused: (41, 46, 66),
            overlay: (40, 43, 61),
            accent: (122, 162, 247),
            accent_bg: (41, 49, 71),
            selection: (41, 46, 66),
            text: (192, 202, 245),
            text_dim: (169, 177, 214),
            text_muted: (86, 95, 137),
            prompt_bg: (36, 44, 72),
            running_bg: (41, 46, 66),
            success_bg: (43, 50, 47),
            warning_bg: (50, 45, 46),
            error_bg: (51, 33, 43),
            diff_add_bg: (38, 63, 75),
            diff_add_emph_bg: (45, 86, 98),
            diff_del_bg: (57, 40, 50),
            diff_del_emph_bg: (74, 47, 56),
            success: (115, 218, 202),
            warning: (255, 158, 100),
            error: (219, 75, 75),
            code_keyword: (125, 207, 255),
            code_string: (158, 206, 106),
            code_type: (42, 195, 222),
            code_function: (122, 162, 247),
        }
    }

    /// The built-in Tokyo Night storm palette.
    pub const fn tokyo_night_storm() -> Self {
        Self {
            bg: (36, 40, 59),
            surface: (38, 43, 62),
            surface_focused: (41, 46, 66),
            overlay: (46, 51, 75),
            accent: (122, 162, 247),
            accent_bg: (50, 60, 89),
            selection: (41, 46, 66),
            text: (192, 202, 245),
            text_dim: (169, 177, 214),
            text_muted: (86, 95, 137),
            prompt_bg: (43, 54, 88),
            running_bg: (41, 46, 66),
            success_bg: (52, 62, 65),
            warning_bg: (59, 56, 64),
            error_bg: (60, 45, 61),
            diff_add_bg: (45, 73, 90),
            diff_add_emph_bg: (50, 93, 109),
            diff_del_bg: (64, 49, 66),
            diff_del_emph_bg: (80, 54, 69),
            success: (115, 218, 202),
            warning: (255, 158, 100),
            error: (219, 75, 75),
            code_keyword: (125, 207, 255),
            code_string: (158, 206, 106),
            code_type: (42, 195, 222),
            code_function: (122, 162, 247),
        }
    }

    /// The built-in Tokyo Night day palette.
    pub const fn tokyo_night_day() -> Self {
        Self {
            bg: (225, 226, 231),
            surface: (212, 214, 225),
            surface_focused: (196, 200, 218),
            overlay: (238, 239, 242),
            accent: (47, 121, 227),
            accent_bg: (197, 209, 230),
            selection: (196, 200, 218),
            text: (55, 96, 191),
            text_dim: (97, 114, 176),
            text_muted: (132, 140, 181),
            prompt_bg: (208, 213, 227),
            running_bg: (196, 200, 218),
            success_bg: (207, 212, 208),
            warning_bg: (215, 212, 211),
            error_bg: (221, 205, 210),
            diff_add_bg: (180, 205, 212),
            diff_add_emph_bg: (153, 192, 201),
            diff_del_bg: (217, 199, 204),
            diff_del_emph_bg: (213, 184, 190),
            success: (88, 117, 57),
            warning: (177, 92, 0),
            error: (198, 67, 67),
            code_keyword: (0, 113, 151),
            code_string: (88, 117, 57),
            code_type: (24, 128, 146),
            code_function: (41, 109, 207),
        }
    }

    /// The built-in Kanagawa wave palette.
    pub const fn kanagawa_wave() -> Self {
        Self {
            bg: (31, 31, 40),
            surface: (32, 40, 55),
            surface_focused: (34, 50, 73),
            overlay: (33, 44, 63),
            accent: (230, 195, 132),
            accent_bg: (63, 57, 55),
            selection: (34, 50, 73),
            text: (220, 215, 186),
            text_dim: (200, 192, 147),
            text_muted: (114, 113, 105),
            prompt_bg: (45, 79, 103),
            running_bg: (34, 50, 73),
            success_bg: (43, 51, 40),
            warning_bg: (73, 68, 60),
            error_bg: (67, 36, 43),
            diff_add_bg: (43, 51, 40),
            diff_add_emph_bg: (84, 104, 76),
            diff_del_bg: (67, 36, 43),
            diff_del_emph_bg: (137, 51, 56),
            success: (152, 187, 108),
            warning: (192, 163, 110),
            error: (232, 36, 36),
            code_keyword: (149, 127, 184),
            code_string: (152, 187, 108),
            code_type: (122, 168, 159),
            code_function: (126, 156, 216),
        }
    }

    /// The built-in Kanagawa dragon palette.
    pub const fn kanagawa_dragon() -> Self {
        Self {
            bg: (24, 22, 22),
            surface: (31, 30, 30),
            surface_focused: (40, 39, 39),
            overlay: (35, 34, 34),
            accent: (196, 178, 138),
            accent_bg: (46, 42, 37),
            selection: (34, 50, 73),
            text: (197, 201, 197),
            text_dim: (200, 192, 147),
            text_muted: (115, 124, 115),
            prompt_bg: (57, 56, 54),
            running_bg: (40, 39, 39),
            success_bg: (43, 51, 40),
            warning_bg: (73, 68, 60),
            error_bg: (67, 36, 43),
            diff_add_bg: (43, 51, 40),
            diff_add_emph_bg: (84, 104, 76),
            diff_del_bg: (67, 36, 43),
            diff_del_emph_bg: (137, 51, 56),
            success: (138, 154, 123),
            warning: (182, 146, 123),
            error: (232, 36, 36),
            code_keyword: (137, 146, 167),
            code_string: (138, 154, 123),
            code_type: (142, 164, 162),
            code_function: (139, 164, 176),
        }
    }

    /// The built-in Kanagawa lotus palette.
    pub const fn kanagawa_lotus() -> Self {
        Self {
            bg: (242, 236, 188),
            surface: (229, 230, 199),
            surface_focused: (199, 215, 224),
            overlay: (220, 213, 172),
            accent: (168, 100, 22),
            accent_bg: (241, 222, 162),
            selection: (201, 203, 209),
            text: (84, 84, 100),
            text_dim: (112, 112, 116),
            text_muted: (139, 136, 130),
            prompt_bg: (181, 203, 210),
            running_bg: (231, 219, 160),
            success_bg: (213, 214, 164),
            warning_bg: (249, 215, 145),
            error_bg: (234, 205, 169),
            diff_add_bg: (183, 208, 174),
            diff_add_emph_bg: (146, 176, 134),
            diff_del_bg: (217, 165, 148),
            diff_del_emph_bg: (216, 123, 115),
            success: (89, 114, 61),
            warning: (142, 92, 12),
            error: (200, 64, 83),
            code_keyword: (98, 76, 131),
            code_string: (111, 137, 78),
            code_type: (89, 123, 117),
            code_function: (77, 105, 155),
        }
    }

    /// The built-in Ayu dark palette.
    pub const fn ayu_dark() -> Self {
        Self {
            bg: (16, 20, 28),
            surface: (13, 16, 23),
            surface_focused: (20, 24, 33),
            overlay: (15, 19, 26),
            accent: (230, 180, 80),
            accent_bg: (48, 44, 36),
            selection: (25, 49, 85),
            text: (191, 189, 182),
            text_dim: (104, 104, 105),
            text_muted: (90, 99, 120),
            prompt_bg: (49, 45, 34),
            running_bg: (20, 24, 33),
            success_bg: (28, 42, 36),
            warning_bg: (40, 32, 32),
            error_bg: (40, 28, 35),
            diff_add_bg: (32, 49, 38),
            diff_add_emph_bg: (45, 71, 45),
            diff_del_bg: (50, 33, 42),
            diff_del_emph_bg: (77, 44, 53),
            success: (112, 191, 86),
            warning: (255, 143, 64),
            error: (217, 87, 87),
            code_keyword: (255, 143, 64),
            code_string: (170, 217, 76),
            code_type: (89, 194, 255),
            code_function: (255, 180, 84),
        }
    }

    /// The built-in Ayu light palette.
    pub const fn ayu_light() -> Self {
        Self {
            bg: (252, 252, 252),
            surface: (248, 249, 250),
            surface_focused: (235, 238, 240),
            overlay: (255, 255, 255),
            accent: (126, 75, 0),
            accent_bg: (239, 234, 227),
            selection: (215, 228, 246),
            text: (92, 97, 102),
            text_dim: (130, 142, 159),
            text_muted: (105, 113, 122),
            prompt_bg: (254, 238, 195),
            running_bg: (234, 240, 249),
            success_bg: (234, 240, 231),
            warning_bg: (248, 242, 237),
            error_bg: (250, 240, 240),
            diff_add_bg: (229, 242, 222),
            diff_add_emph_bg: (206, 232, 193),
            diff_del_bg: (252, 234, 236),
            diff_del_emph_bg: (253, 218, 222),
            success: (102, 151, 81),
            warning: (207, 123, 65),
            error: (230, 80, 80),
            code_keyword: (208, 110, 40),
            code_string: (108, 144, 2),
            code_type: (28, 139, 198),
            code_function: (186, 128, 1),
        }
    }

    /// The built-in One dark palette (One Half dark).
    pub const fn one_dark() -> Self {
        Self {
            bg: (40, 44, 52),
            surface: (49, 54, 64),
            surface_focused: (61, 68, 81),
            overlay: (33, 37, 43),
            accent: (97, 175, 239),
            accent_bg: (49, 64, 80),
            selection: (71, 78, 93),
            text: (220, 223, 228),
            text_dim: (145, 155, 170),
            text_muted: (92, 99, 112),
            prompt_bg: (33, 37, 43),
            running_bg: (49, 54, 64),
            success_bg: (55, 64, 61),
            warning_bg: (63, 62, 61),
            error_bg: (64, 52, 60),
            diff_add_bg: (60, 71, 64),
            diff_add_emph_bg: (74, 89, 73),
            diff_del_bg: (71, 55, 63),
            diff_del_emph_bg: (93, 63, 71),
            success: (152, 195, 121),
            warning: (229, 192, 123),
            error: (224, 108, 117),
            code_keyword: (198, 120, 221),
            code_string: (152, 195, 121),
            code_type: (229, 192, 123),
            code_function: (97, 175, 239),
        }
    }

    /// The built-in One light palette (One Half light).
    pub const fn one_light() -> Self {
        Self {
            bg: (250, 250, 250),
            surface: (240, 240, 240),
            surface_focused: (228, 230, 232),
            overlay: (255, 255, 255),
            accent: (1, 132, 188),
            accent_bg: (220, 236, 243),
            selection: (191, 206, 255),
            text: (56, 58, 66),
            text_dim: (111, 115, 125),
            text_muted: (160, 161, 167),
            prompt_bg: (240, 240, 240),
            running_bg: (231, 233, 234),
            success_bg: (226, 238, 226),
            warning_bg: (243, 236, 220),
            error_bg: (248, 232, 231),
            diff_add_bg: (223, 236, 223),
            diff_add_emph_bg: (202, 225, 202),
            diff_del_bg: (247, 229, 227),
            diff_del_emph_bg: (245, 212, 209),
            success: (70, 120, 74),
            warning: (138, 102, 27),
            error: (185, 79, 71),
            code_keyword: (166, 38, 164),
            code_string: (73, 147, 72),
            code_type: (177, 121, 1),
            code_function: (1, 132, 188),
        }
    }

    /// The built-in Sha-Chi dark palette: the ink-and-cinnabar look of
    /// *Phantom Blade Zero* — near-black ink with a cold green-grey cast, rain,
    /// and cinnabar red as the one loud color. Blue is the other borrowed
    /// accent: the blue spider lilies carry success, while the parry blue and
    /// the gold of Mó Yuan's mask tint only the code roles.
    pub const fn sha_chi_dark() -> Self {
        Self {
            bg: (14, 16, 17),
            surface: (21, 24, 25),
            surface_focused: (30, 34, 35),
            overlay: (25, 28, 29),
            accent: (218, 74, 56),
            accent_bg: (53, 27, 24),
            selection: (58, 30, 26),
            text: (228, 225, 215),
            text_dim: (152, 154, 148),
            text_muted: (105, 108, 104),
            prompt_bg: (38, 24, 23),
            running_bg: (30, 34, 35),
            success_bg: (22, 32, 52),
            warning_bg: (44, 34, 20),
            error_bg: (52, 22, 21),
            diff_add_bg: (26, 44, 37),
            diff_add_emph_bg: (40, 68, 55),
            diff_del_bg: (56, 25, 24),
            diff_del_emph_bg: (86, 34, 32),
            success: (110, 156, 240),
            warning: (214, 164, 84),
            error: (236, 106, 96),
            code_keyword: (228, 98, 76),
            code_string: (132, 186, 140),
            code_type: (118, 170, 220),
            code_function: (206, 168, 92),
        }
    }

    /// The built-in Sha-Chi light palette: the same ink-and-cinnabar scheme
    /// washed onto Xuan paper — warm unpainted white, charcoal ink, cinnabar
    /// red deepened so it still holds its own on a pale ground, and the blue
    /// lily of the dark palette darkened for the same reason.
    pub const fn sha_chi_light() -> Self {
        Self {
            bg: (240, 235, 225),
            surface: (233, 227, 215),
            surface_focused: (223, 216, 202),
            overlay: (247, 244, 236),
            accent: (150, 34, 26),
            accent_bg: (244, 222, 214),
            selection: (232, 208, 199),
            text: (32, 34, 34),
            text_dim: (94, 98, 96),
            text_muted: (132, 134, 128),
            prompt_bg: (234, 226, 213),
            running_bg: (228, 232, 230),
            success_bg: (214, 228, 244),
            warning_bg: (246, 232, 203),
            error_bg: (245, 213, 207),
            diff_add_bg: (214, 234, 216),
            diff_add_emph_bg: (186, 219, 190),
            diff_del_bg: (246, 216, 210),
            diff_del_emph_bg: (239, 186, 177),
            success: (40, 84, 164),
            warning: (158, 98, 18),
            error: (196, 60, 66),
            code_keyword: (166, 42, 32),
            code_string: (70, 110, 58),
            code_type: (40, 92, 140),
            code_function: (146, 100, 16),
        }
    }
}
