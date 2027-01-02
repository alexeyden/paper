use paper_ui::{
    layout::{elide, hard_wrap, Action, Geometry, Item, Layout},
    paint::{sheet, Controls, Page},
    search::Text,
    sheet::{Block, BlockId, Content, Tone},
    theme::Theme,
    viewport::Viewport,
    wire::Draw,
};
use std::time::Instant;

fn block(sequence: u64, content: Content) -> Block {
    Block {
        id: BlockId {
            session: "fixture".into(),
            sequence,
        },
        revision: sequence,
        content,
        image_artifacts: Vec::new(),
    }
}

fn markdown(sequence: u64, text: impl Into<String>) -> Block {
    block(sequence, Content::Markdown(text.into()))
}

fn shape(layout: &Layout) -> Vec<(String, f32, bool)> {
    layout
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Draw(Draw::Text {
                text, scale, right, ..
            }) => Some((text.clone(), *scale, *right)),
            _ => None,
        })
        .collect()
}

#[test]
fn image_and_user_blocks_leave_equal_gaps_before_the_next_entry() {
    let geometry = Geometry {
        width: 40,
        cell: [10, 28],
    };
    let user = block(2, Content::User("add originals too".into()));
    let user = Layout::build(&user, true, geometry, Theme::LIGHT, &|_| None);
    let user_bottom = user.items[0].vertical().1;
    let gap_after_user = user.height - user_bottom;

    let assistant = markdown(1, "Here are the images.\n\n![Side by side](preview.png)");
    for size in [None, Some([120, 84])] {
        let layout = Layout::build(&assistant, true, geometry, Theme::LIGHT, &|_| size);
        let image = layout
            .items
            .iter()
            .find(|item| matches!(item, Item::Image { .. }))
            .unwrap();
        let gap_before_user = layout.height - image.vertical().1;
        assert!((gap_before_user - gap_after_user).abs() < 0.001);
    }
}

#[test]
fn overlapping_history_windows_preserve_the_visible_anchor() {
    let blocks: Vec<_> = (0..100)
        .map(|id| markdown(id, format!("Entry {id}")))
        .collect();
    let geometry = Geometry {
        width: 40,
        cell: [10, 20],
    };
    let mut viewport = Viewport::default();
    viewport.measure(&blocks[32..], 8.0, geometry, Theme::LIGHT, [], |_| None);
    viewport.scroll_to(4.5, &blocks[32..]);
    viewport.measure(&blocks[32..], 8.0, geometry, Theme::LIGHT, [], |_| None);
    let top = viewport.top();
    let y = viewport.y(top);
    let anchor = &blocks[32 + top].id;
    viewport.replace_window(&blocks[..64], true, false, None);
    viewport.measure(&blocks[..64], 8.0, geometry, Theme::LIGHT, [], |_| None);
    assert_eq!(&blocks[viewport.top()].id, anchor);
    assert!((viewport.y(viewport.top()) - y).abs() < 0.01);
}

#[test]
fn prepending_history_preserves_a_tall_blocks_exact_offset() {
    let long = markdown(
        100,
        (0..100)
            .map(|line| format!("Long response line {line}\n"))
            .collect::<String>(),
    );
    let current = vec![long.clone()];
    let geometry = Geometry {
        width: 80,
        cell: [10, 20],
    };
    let mut viewport = Viewport::default();
    viewport.measure(&current, 24.0, geometry, Theme::LIGHT, [], |_| None);
    viewport.scroll_to(12.0, &current);
    viewport.measure(&current, 24.0, geometry, Theme::LIGHT, [], |_| None);
    let anchor = viewport.top();
    let y = viewport.y(anchor);
    let mut older = (0..5)
        .map(|id| markdown(id, format!("Earlier entry {id}")))
        .collect::<Vec<_>>();
    older.push(long);
    viewport.replace_window(&older, true, false, None);
    viewport.measure(&older, 24.0, geometry, Theme::LIGHT, [], |_| None);
    assert_eq!(older[viewport.top()].id, current[anchor].id);
    assert!((viewport.y(viewport.top()) - y).abs() < 0.01);
}

#[test]
fn merging_history_into_the_anchor_preserves_the_existing_text_position() {
    let text = (0..100)
        .map(|line| format!("Long response line {line}\n\n"))
        .collect::<String>();
    let current = vec![markdown(100, text.clone())];
    let geometry = Geometry {
        width: 80,
        cell: [10, 20],
    };
    let page = Page::new(80, 24.0, 80, geometry.cell);
    let line_y = |viewport: &mut Viewport, blocks: &[Block]| {
        let visible = viewport.measure(blocks, 24.0, geometry, Theme::LIGHT, [], |_| None);
        sheet(
            page,
            Theme::LIGHT,
            viewport,
            visible,
            Controls::ReadOnly,
            1024,
            |_| None,
        )
        .commands
        .iter()
        .find_map(|draw| match draw {
            Draw::Text { at, text, .. } if text == "Long response line 12" => Some(at[1]),
            _ => None,
        })
        .expect("existing text remains visible")
    };
    let mut viewport = Viewport::default();
    viewport.measure(&current, 24.0, geometry, Theme::LIGHT, [], |_| None);
    viewport.scroll_to(12.0, &current);
    let before = line_y(&mut viewport, &current);
    let old_scroll = viewport.scroll();
    let old_height = f64::from(viewport.height(0));

    let mut merged_text = (0..40)
        .map(|line| format!("Older response line {line}\n\n"))
        .collect::<String>();
    merged_text.push_str(&text);
    let merged = markdown(100, merged_text);
    let merged_id = merged.id.clone();
    viewport.replace_window(std::slice::from_ref(&merged), true, false, Some(&merged_id));
    // Key repeat can deliver more scrolling before the replacement is measured.
    viewport.scroll_to(viewport.scroll() - 1.0, std::slice::from_ref(&merged));
    viewport.scroll_to(viewport.scroll() - 1.0, std::slice::from_ref(&merged));
    let after = line_y(&mut viewport, std::slice::from_ref(&merged));
    let growth = f64::from(viewport.height(0)) - old_height;
    assert!(growth >= 40.0, "growth was {growth}");
    assert!(
        (after - before - 2.0).abs() < 0.01,
        "before {before}, after {after}"
    );
    assert!((viewport.scroll() - old_scroll - growth + 2.0).abs() < 0.01);
}

#[test]
fn markdown_link_hits_follow_wrapped_labels_and_table_cells() {
    let md = markdown(1, "[One **long label**](first.md) [Again](first.md)\n\n| File |\n|---|\n| [![Icon](icon.png)](second.md) |");
    let geometry = Geometry {
        width: 10,
        cell: [9, 20],
    };
    let laid = Layout::build(&md, true, geometry, Theme::LIGHT, &|_| None);
    assert_eq!(laid.links, ["first.md", "first.md", "second.md"]);
    let mut wrapped_rows: Vec<_> = laid
        .hits
        .iter()
        .filter_map(|hit| matches!(hit.action, Action::Link(0)).then_some(hit.bounds[1]))
        .collect();
    wrapped_rows.dedup();
    assert!(wrapped_rows.len() > 1);
    for index in 1..laid.links.len() {
        assert!(laid
            .hits
            .iter()
            .any(|hit| matches!(hit.action, Action::Link(found) if found == index)));
    }
}

#[test]
fn table_grid_spans_wrapped_rows_and_aligns_mixed_values() {
    let md = markdown(1, "| Label | Value |\n|---|---:|\n| two words here | 100% |\n| Count | 4044 |\n| Other | [text](file.md) |");
    let layout = Layout::build(
        &md,
        true,
        Geometry {
            width: 21,
            cell: [10, 20],
        },
        Theme::LIGHT,
        &|_| None,
    );
    let mut vertical = Vec::new();
    let mut horizontal = Vec::new();
    let mut values = Vec::new();
    for item in &layout.items {
        match item {
            Item::Draw(Draw::Rect { bounds, color }) if *color == Theme::LIGHT.rule => {
                if bounds[2] == 0.1 {
                    vertical.push(*bounds);
                } else {
                    horizontal.push(*bounds);
                }
            }
            Item::Draw(Draw::Text {
                at, text, right, ..
            }) => {
                assert!(!right);
                if matches!(text.as_str(), "Value" | "100%" | "4044" | "text") {
                    assert_eq!(at[0], 11.0);
                    values.push(text.as_str());
                }
            }
            _ => {}
        }
    }
    assert_eq!(values, ["Value", "100%", "4044", "text"]);
    assert_eq!(horizontal.len(), 5);
    assert!(horizontal[2][1] - horizontal[1][1] > 2.0);
    assert_eq!(vertical.len(), 3);
    for (bounds, left) in vertical.iter().zip([0.0, 10.45, 20.9]) {
        assert!((bounds[0] - left).abs() < 0.001);
        assert_eq!(bounds[1], horizontal[0][1]);
        assert_eq!(bounds[1] + bounds[3], horizontal[4][1] + horizontal[4][3]);
    }
}

#[test]
fn fixed_metrics_markdown_and_disclosure() {
    let md = markdown(1, "# Guide\n\nText **bold** *italic* and `chip`\n\n> A quote\n\n- First\n- Second\n\n```sh\necho 雪\n```\n\n| Label | Value |\n|---|---:|\n| Wide 猫 | 42 |\n\n![tiny](tiny.png) ![missing](bad.png)");
    let geometry = Geometry {
        width: 15,
        cell: [9, 20],
    };
    let layout = Layout::build(&md, true, geometry, Theme::LIGHT, &|path| {
        (path == "tiny.png").then_some([45, 40])
    });
    let runs = shape(&layout);
    assert_eq!(runs[0], ("Guide".into(), 1.8, false));
    assert!(runs.contains(&("42".into(), 1.0, false)));
    assert!(layout.items.iter().any(
        |item| matches!(item, Item::Draw(Draw::Text { text, font: 2, .. }) if text == "italic")
    ));
    assert_eq!(layout.code, ["echo 雪\n"]);
    let mut view = Viewport::default();
    let page = Page::new(24, 40.0, 15, geometry.cell);
    let visible = view.measure(
        std::slice::from_ref(&md),
        f64::from(page.height),
        geometry,
        Theme::LIGHT,
        [0],
        |_| None,
    );
    let frame = sheet(
        page,
        Theme::LIGHT,
        &view,
        visible,
        Controls::Interactive(None),
        128,
        |_| None,
    );
    assert!(frame.targets.is_empty());
    assert!(!frame
        .commands
        .iter()
        .any(|draw| matches!(draw, Draw::Text { text, .. } if text == "⧉")));
    let images = layout
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Image {
                bounds,
                alt,
                resolved,
                ..
            } => Some((bounds[2], bounds[3], alt.as_str(), *resolved)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        images,
        [(5.0, 2.0, "tiny", true), (15.0, 1.0, "missing", false)]
    );
    let dark = Layout::build(&md, true, geometry, Theme::DARK, &|_| None);
    assert!(
        matches!(&dark.items[0], Item::Draw(Draw::Text { color, .. }) if *color == Theme::DARK.ink)
    );

    let tool = block(
        2,
        Content::Disclosure {
            title: "fs.read · Completed".into(),
            text: "Arguments\nContents: snow".into(),
            tone: Tone::Normal,
            open: false,
        },
    );
    let closed = Layout::build(&tool, false, geometry, Theme::LIGHT, &|_| None);
    let open = Layout::build(&tool, true, geometry, Theme::LIGHT, &|_| None);
    let closed_runs = shape(&closed);
    assert_eq!(closed_runs[0], ("▸".into(), 2.0, false));
    assert!(closed_runs[1].0.starts_with("fs.read · "));
    assert_eq!(closed_runs[1].1, 1.0);
    assert!(shape(&open)
        .iter()
        .all(|(text, _, _)| text != "▾" && text != "▸"));
    assert!(open.hits.is_empty());
    assert!(matches!(closed.hits[0].action, Action::Toggle));
    assert_eq!(closed.hits[0].bounds, [0.0, 0.0, 2.0, 2.0]);
    assert!(shape(&open).iter().any(|(text, _, _)| text == "Arguments"));
    assert!(open.height > closed.height);
    let failed = block(
        2,
        Content::Disclosure {
            title: "fs.read · Failed".into(),
            text: "Permission denied".into(),
            tone: Tone::Error,
            open: true,
        },
    );
    let failed = Layout::build(&failed, true, geometry, Theme::DARK, &|_| None);
    assert!(failed.items.iter().any(|item| matches!(item,
        Item::Draw(Draw::Text { color, text, .. }) if *color == Theme::DARK.error && text.starts_with("fs.read")
    )));
}

#[test]
fn width_boundaries_preserve_source_and_vertical_clip_reaches_large_block() {
    assert_eq!(
        hard_wrap("e\u{301}雪\n\n雪x", 2),
        ["e\u{301}", "雪", "", "雪", "x"]
    );
    assert_eq!(hard_wrap("雪", 1), ["…"]);
    assert_eq!(elide("雪雪雪", 4), "雪…");
    let prefix = "longwordthatwontfit\n\n";
    let mut source = prefix.to_owned();
    source.push_str("```\n");
    for row in 0..5_000 {
        source.push_str(&format!("row {row}\n"));
    }
    source.push_str("```\n");
    let blocks = vec![markdown(1, source.clone())];
    let cell = [9, 20];
    let mut view = Viewport::default();
    let page = Page::new(42, 16.0, 24, cell);
    let range = view.measure(
        &blocks,
        16.0,
        Geometry { width: 24, cell },
        Theme::LIGHT,
        [0],
        |_| None,
    );
    let frame = sheet(
        page,
        Theme::LIGHT,
        &view,
        range,
        Controls::Interactive(None),
        128,
        |_| None,
    );
    assert!(frame
        .commands
        .iter()
        .any(|command| matches!(command, Draw::Text { text, .. } if text == "row 4999")));
    assert!(!frame
        .commands
        .iter()
        .any(|command| matches!(command, Draw::Text { text, .. } if text == "row 1")));
    assert_eq!(blocks[0].content.text(), source);
    assert!(frame.commands.len() < 32);
    assert!(frame.commands.iter().any(|draw| {
        matches!(draw, Draw::Rect { bounds: [left, _, 0.60, _], color } if *left >= page.x + page.width as f32 && *color == Theme::LIGHT.scrollbar)
    }));
}

#[test]
fn wide_pages_keep_padding_inside_the_sheet_when_resized() {
    let blocks = [markdown(1, "alpha beta gamma delta ".repeat(100))];
    let cell = [9, 20];
    let mut view = Viewport::default();
    for columns in [42, 80] {
        let page = Page::wide(columns, 20.0, cell);
        assert_eq!(page.x, 5.0);
        assert_eq!(page.width, usize::from(columns - 10));
        let range = view.measure(
            &blocks,
            f64::from(page.height),
            Geometry {
                width: page.width,
                cell,
            },
            Theme::LIGHT,
            [],
            |_| None,
        );
        let frame = sheet(
            page,
            Theme::LIGHT,
            &view,
            range,
            Controls::Interactive(None),
            128,
            |_| None,
        );
        assert!(frame.commands.iter().any(|draw| {
            matches!(draw, Draw::Rounded { bounds, color, .. }
                if *color == Theme::LIGHT.paper
                    && *bounds == [2.0, 0.0, f32::from(columns - 4), page.height])
        }));
        assert_eq!(frame.scrollbar_left, Some(f32::from(columns - 2)));
    }
}

#[test]
fn user_messages_have_an_unlabeled_accent() {
    let user = block(1, Content::User("A sent message".into()));
    for theme in [Theme::LIGHT, Theme::DARK] {
        let layout = Layout::build(
            &user,
            true,
            Geometry {
                width: 20,
                cell: [9, 20],
            },
            theme,
            &|_| None,
        );
        assert_eq!(shape(&layout), [("A sent message".into(), 1.0, false)]);
        assert!(
            matches!(layout.items[0], Item::Draw(Draw::Rounded { bounds: [0.0, 0.0, 20.0, _], radius, color }) if color == theme.user_paper && radius == [4.0/9.0, 4.0/20.0])
        );
    }
}

#[test]
fn activity_bubbles_keep_their_hit_boxes_and_round_in_pixel_space() {
    use paper_ui::sheet::{ToolEntry, ToolGroup, ToolStatus};
    let activity = Content::Activity {
        icon: "…",
        title: "Thinking".into(),
        text: String::new(),
    };
    let tools = Content::ToolGroup(ToolGroup {
        calls: [ToolStatus::Completed, ToolStatus::Running]
            .into_iter()
            .map(|status| ToolEntry {
                name: "fs.read".into(),
                preview: None,
                path: Some("notes.md".into()),
                arguments: None,
                output: None,
                status,
            })
            .collect(),
        reasoning: None,
    });
    for (content, count) in [(activity, 1), (tools, 2)] {
        let layout = Layout::build(
            &block(1, content),
            false,
            Geometry {
                width: 40,
                cell: [8, 20],
            },
            Theme::DARK,
            &|_| None,
        );
        assert_eq!(layout.hits.len(), count);
        for hit in &layout.hits {
            assert!(layout.items.iter().any(|item| matches!(item,
                Item::Draw(Draw::Rounded {bounds,radius,..}) if *bounds==hit.bounds && *radius==[0.5,0.2]
            )));
        }
    }
}

#[test]
fn prose_wraps_at_words_and_keeps_styled_parts_of_a_word_together() {
    let cell = [9, 20];
    let plain = block(
        1,
        Content::Plain {
            label: None,
            text: "alpha beta gamma supercalifragilistic   \nend".into(),
            tone: Tone::Normal,
        },
    );
    let rows = |width| {
        shape(&Layout::build(
            &plain,
            true,
            Geometry { width, cell },
            Theme::LIGHT,
            &|_| None,
        ))
        .into_iter()
        .map(|(text, _, _)| text)
        .collect::<Vec<_>>()
    };
    assert_eq!(
        rows(10),
        ["alpha beta", "gamma", "supercalif", "ragilistic", "end"]
    );
    assert_eq!(
        rows(20),
        ["alpha beta gamma", "supercalifragilistic", "end"]
    );

    let styled = markdown(1, "xx inter**nation**al maybe");
    let layout = Layout::build(
        &styled,
        true,
        Geometry { width: 14, cell },
        Theme::LIGHT,
        &|_| None,
    );
    let runs = layout
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Draw(Draw::Text { at, text, .. }) => Some((text.as_str(), at[1])),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        runs,
        [
            ("xx", 0.0),
            ("inter", 1.0),
            ("nation", 1.0),
            ("al", 1.0),
            ("maybe", 2.0)
        ]
    );
}

#[test]
fn search_reveals_wrapped_text_in_a_collapsed_entry() {
    let blocks = [block(
        1,
        Content::Disclosure {
            title: "Tool details".into(),
            text: format!(
                "{}Needle spanning rows\n{}",
                "ordinary line\n".repeat(30),
                "other line\n".repeat(30)
            ),
            tone: Tone::Normal,
            open: false,
        },
    )];
    let geometry = Geometry {
        width: 15,
        cell: [9, 20],
    };
    let mut view = Viewport::default();
    view.measure(&blocks, 8.0, geometry, Theme::LIGHT, [0], |_| None);
    assert!(view.total() < 3.0);

    let text = Text::new(Layout::search_source(&blocks[0], geometry));
    let matched = text.matches("needle spanning").next().unwrap();
    view.set_search(Some((0, matched)), &blocks);
    view.measure(&blocks, 8.0, geometry, Theme::LIGHT, [], |_| None);
    let bounds: Vec<_> = view.match_bounds().collect();
    assert_eq!(bounds.len(), 2);
    assert!(bounds[1][1] > bounds[0][1]);
    assert!(bounds.iter().all(|&[_, y, _, h]| y >= 0.0 && y + h <= 8.0));

    view.set_search(None, &blocks);
    view.measure(&blocks, 8.0, geometry, Theme::LIGHT, [], |_| None);
    assert!(view.total() < 3.0);
    assert_eq!(view.match_bounds().count(), 0);
}

#[test]
fn search_highlights_styled_markdown_and_preserves_unicode_offsets() {
    let geometry = Geometry {
        width: 13,
        cell: [9, 20],
    };
    let blocks = [markdown(1, "İstanbul **Needle** spanning lines")];
    let source = Layout::search_source(&blocks[0], geometry);
    let text = Text::new(source.clone());
    let matched = text.matches("needle spanning").next().unwrap();
    assert_eq!(&source[matched.clone()], "Needle spanning");
    let istanbul = text.matches("i\u{307}stanbul").next().unwrap();
    assert_eq!(&source[istanbul], "İstanbul");

    let mut view = Viewport::default();
    view.set_search(Some((0, matched)), &blocks);
    view.measure(&blocks, 8.0, geometry, Theme::LIGHT, [0], |_| None);
    let bounds: Vec<_> = view.match_bounds().collect();
    assert_eq!(bounds.len(), 2);
    assert_eq!(bounds[0][2], 6.0);
    assert_eq!(bounds[1][2], 8.0);
    assert!(bounds[1][1] > bounds[0][1]);
}

#[test]
fn tagged_code_uses_theme_colors_and_keeps_plain_fallback_and_source() {
    let geometry = Geometry {
        width: 42,
        cell: [9, 20],
    };
    let code = "fn main() {\n\tlet text = \"雪\";  \n}\n";
    for theme in [Theme::LIGHT, Theme::DARK] {
        for (fence, highlight) in [
            ("RuSt title=example", true),
            ("unrecognized-language", false),
            ("", false),
        ] {
            let block = markdown(1, format!("```{fence}\n{code}```\n"));
            let layout = Layout::build(&block, true, geometry, theme, &|_| None);
            assert_eq!(layout.code, [code]);
            let highlighted = layout.items.iter().any(|item| {
                matches!(item, Item::Draw(Draw::Text { text, color, .. }) if text == "fn" && *color != theme.ink)
            });
            assert_eq!(highlighted, highlight, "fence {fence:?}");
            if !highlight {
                assert!(layout.items.iter().all(|item| {
                    !matches!(item, Item::Draw(Draw::Text { color, .. }) if *color != theme.ink)
                }));
                assert_eq!(shape(&layout)[1].0, " let text = \"雪\";  ");
            }
        }
    }
}

#[test]
fn code_highlighting_survives_wrapping_and_search_crosses_color_boundaries() {
    let geometry = Geometry {
        width: 13,
        cell: [9, 20],
    };
    let python = markdown(
        1,
        "```python\ndoc = \"\"\"start\nwrapped Words here\ndone\"\"\"\n```\n",
    );
    let layout = Layout::build(&python, true, geometry, Theme::LIGHT, &|_| None);
    for row in ["wrapped Wor", "ds here"] {
        assert!(layout.items.iter().any(|item| {
            matches!(item, Item::Draw(Draw::Text { text, color, .. }) if text == row && *color == Theme::LIGHT.accent)
        }), "expected string color for {row:?}: {:?}", layout.items);
    }

    let blocks = [markdown(1, "```rs\nlet answer = 42;\n```\n")];
    let source = Layout::search_source(&blocks[0], geometry);
    let text = Text::new(source);
    let matched = text.matches("let answer").next().unwrap();
    let mut view = Viewport::default();
    view.set_search(Some((0, matched)), &blocks);
    view.measure(&blocks, 8.0, geometry, Theme::LIGHT, [0], |_| None);
    assert_eq!(
        view.match_bounds().collect::<Vec<_>>(),
        [[1.0, 0.3, 10.0, 1.0]]
    );
    let layout = view.layout(0).unwrap();
    assert!(layout.items.iter().any(|item| {
        matches!(item, Item::Draw(Draw::Text { text, color, .. }) if text == "let" && *color != Theme::LIGHT.ink)
    }));
    assert!(layout.items.iter().any(|item| {
        matches!(item, Item::Draw(Draw::Text { text, color, .. }) if text.contains(" answer") && *color == Theme::LIGHT.ink)
    }));
}

#[test]
fn two_screen_overscan_warms_without_painting_or_rebuilding() {
    let blocks = (0..400)
        .map(|i| markdown(i, format!("Entry {i}")))
        .collect::<Vec<_>>();
    let geometry = Geometry {
        width: 45,
        cell: [9, 20],
    };
    let page = 12.0;
    let mut view = Viewport::default();
    view.measure(&blocks, page, geometry, Theme::LIGHT, [], |_| None);
    view.scroll_to(120.0, &blocks);
    let visible = view.measure(&blocks, page, geometry, Theme::LIGHT, [], |_| None);
    for (index, _) in blocks.iter().enumerate() {
        let top = f64::from(view.y(index));
        let bottom = top + f64::from(view.height(index));
        if bottom >= -2.0 * page && top <= 3.0 * page {
            assert!(view.layout(index).is_some(), "block {index} was not warmed");
        }
    }
    assert!(view.layout(0).is_none());
    assert!(view.layout(blocks.len() - 1).is_none());
    let frame = sheet(
        Page::new(80, page as f32, 45, geometry.cell),
        Theme::LIGHT,
        &view,
        visible.clone(),
        Controls::ReadOnly,
        1024,
        |_| None,
    );
    assert!(!frame.commands.iter().any(|draw| {
        matches!(draw, Draw::Text { text, .. } if text == "Entry 0" || text == "Entry 399")
    }));
    assert!(frame.targets.is_empty());
    assert!(visible.start > 0 && visible.end < blocks.len());

    for _ in 0..4 {
        view.scroll_to(view.scroll() + 1.0, &blocks);
        for index in 0..blocks.len() {
            let top = f64::from(view.y(index));
            let bottom = top + f64::from(view.height(index));
            if bottom > 0.0 && top < page {
                assert!(
                    view.layout(index).is_some(),
                    "visible block {index} was cold"
                );
            }
        }
        view.measure(&blocks, page, geometry, Theme::LIGHT, [], |_| None);
    }
    let measured = view.counts.measured;
    view.measure(&blocks, page, geometry, Theme::LIGHT, [], |_| None);
    assert_eq!(view.counts.measured, measured);

    let index = view.top();
    let markdown_before = view.counts.markdown;
    let mut changed = blocks[index].clone();
    changed.revision += 1;
    let mut blocks = blocks;
    blocks[index] = changed;
    view.measure(&blocks, page, geometry, Theme::LIGHT, [index], |_| None);
    assert_eq!(view.counts.markdown - markdown_before, 1);
}

#[test]
fn visible_layout_stays_bounded_and_batch_parses_once() {
    let mut view = Viewport::default();
    let mut blocks = (1..=10_000)
        .map(|i| markdown(i, format!("Paragraph {i}")))
        .collect::<Vec<_>>();
    let geometry = Geometry {
        width: 45,
        cell: [9, 20],
    };
    let start = Instant::now();
    view.measure(
        &blocks,
        27.0,
        geometry,
        Theme::LIGHT,
        0..blocks.len(),
        |_| None,
    );
    assert!(view.counts.measured < 64, "{:?}", view.counts);
    let mut frames = 0;
    for tick in 0..200 {
        view.scroll_to(f64::from(tick * 4), &blocks);
        let old = view.counts.measured;
        let visible = view.measure(&blocks, 27.0, geometry, Theme::LIGHT, [], |_| None);
        assert!(
            view.counts.measured - old < 64,
            "tick {tick}: {:?}",
            view.counts
        );
        let frame = sheet(
            Page::new(80, 27.0, 45, geometry.cell),
            Theme::LIGHT,
            &view,
            visible,
            Controls::Interactive(None),
            256,
            |_| None,
        );
        assert!(frame.commands.len() < 96);
        frames += 1;
    }
    let scroll_counts = view.counts;
    let scroll_time = start.elapsed();
    view.scroll_to(view.total(), &blocks);
    view.measure(&blocks, 27.0, geometry, Theme::LIGHT, [], |_| None);
    let before = view.counts.markdown;
    let block = blocks.last_mut().unwrap();
    let Content::Markdown(text) = &mut block.content else {
        unreachable!()
    };
    for _ in 0..100 {
        text.push('x');
        block.revision += 1;
    }
    let batch = Instant::now();
    let visible = view.measure(&blocks, 27.0, geometry, Theme::LIGHT, [9999; 100], |_| None);
    let frame = sheet(
        Page::new(80, 27.0, 45, geometry.cell),
        Theme::LIGHT,
        &view,
        visible,
        Controls::Interactive(None),
        256,
        |_| None,
    );
    assert!(!frame.commands.is_empty());
    assert_eq!(view.counts.markdown - before, 1);
    println!("10,000 blocks, initial layout plus {frames} scroll frames: {scroll_counts:?} in {scroll_time:?}. Batch of 100 deltas: one parse and paint in {:?}.", batch.elapsed());
}

#[test]
fn anchored_reading_survives_image_arrival_collapse_resize_and_streaming() {
    let mut view = Viewport::default();
    let mut blocks = (1..=60)
        .map(|i| markdown(i, "Paragraph"))
        .collect::<Vec<_>>();
    blocks[9] = markdown(10, "![img](asset.png)");
    blocks[10] = block(
        11,
        Content::Disclosure {
            title: "Tool".into(),
            text: "Successful result".into(),
            tone: Tone::Normal,
            open: true,
        },
    );
    let geometry = Geometry {
        width: 30,
        cell: [9, 20],
    };
    view.measure(&blocks, 11.0, geometry, Theme::LIGHT, [], |_| None);
    view.scroll_to(30.5, &blocks);
    view.measure(&blocks, 11.0, geometry, Theme::LIGHT, [], |_| None);
    let anchor = view.top();
    let y = view.y(anchor);
    assert!(anchor > 10 && anchor < 15);
    let dims = |path: &str| (path == "asset.png").then_some([70, 235]);
    view.measure(&blocks, 11.0, geometry, Theme::LIGHT, [], dims);
    assert_eq!(view.top(), anchor);
    assert!((view.y(anchor) - y).abs() < 0.01);
    assert!(view.toggle(10, &blocks));
    blocks.push(markdown(61, "Streaming additional content"));
    view.measure(
        &blocks,
        9.0,
        Geometry {
            width: 15,
            ..geometry
        },
        Theme::LIGHT,
        [60],
        dims,
    );
    assert_eq!(view.top(), anchor);
    assert!((view.y(anchor) - y).abs() < 0.01);
}

#[test]
fn diagrams_only_queue_complete_visible_fences_and_restores_preview_after_search() {
    use paper_ui::layout::{diagram_source, Diagram, MERMAID_LIMIT, VPLOT_LIMIT};
    let geometry = Geometry {
        width: 40,
        cell: [10, 20],
    };
    for source in [
        "```mermaid\nflowchart LR\nA-->B\n".to_owned(),
        "````mermaid\nflowchart LR\nA-->B\n```".to_owned(),
        "```vplot\ncanvas(120,80)\n".to_owned(),
        format!("```vplot\n{}\n```", "x".repeat(VPLOT_LIMIT + 1)),
        format!("```mermaid\n{}\n```", "x".repeat(MERMAID_LIMIT + 1)),
    ] {
        let layout = Layout::build(&markdown(1, source), true, geometry, Theme::LIGHT, &|_| {
            None
        });
        assert!(layout.image_sizes.is_empty());
        assert_eq!(layout.code.len(), 1);
    }
    for (kind, lang, code) in [
        (Diagram::Mermaid, "Mermaid", "flowchart LR\nA-->Needle\n"),
        (
            Diagram::Vplot,
            "VPlot",
            "canvas(100,50).fillText('Needle',0,12)\n",
        ),
    ] {
        for (fence, theme, dark) in [("```", Theme::LIGHT, false), ("~~~", Theme::DARK, true)] {
            let blocks = [markdown(1, format!("{fence}{lang} title\n{code}{fence}\n"))];
            let mut view = Viewport::default();
            let visible = view.measure(&blocks, 20., geometry, theme, [0], |_| None);
            let page = Page::new(50, 20., 40, geometry.cell);
            let frame = sheet(page, theme, &view, visible, Controls::ReadOnly, 128, |_| {
                None
            });
            assert_eq!(frame.images.len(), 1);
            assert_eq!(diagram_source(&frame.images[0]), Some((kind, code, dark)));
            assert_eq!(view.layout(0).unwrap().code, [code]);
            let size = |_: &str| Some([800, 200]);
            let visible = view.measure(&blocks, 20., geometry, theme, [], size);
            let frame = sheet(page, theme, &view, visible, Controls::ReadOnly, 128, |_| {
                Some("preview".into())
            });
            assert!(frame.commands.iter().any(|draw| matches!(
                draw,
                Draw::Image {
                    bounds: [_, _, 40., 5.],
                    ..
                }
            )));
            let matched = Text::new(Layout::search_source(&blocks[0], geometry))
                .matches("needle")
                .next()
                .unwrap();
            view.set_search(Some((0, matched)), &blocks);
            view.measure(&blocks, 20., geometry, theme, [], size);
            assert_eq!(view.match_bounds().count(), 1);
            assert!(shape(view.layout(0).unwrap())
                .iter()
                .any(|row| row.0.contains("Needle")));
            view.set_search(None, &blocks);
            view.measure(&blocks, 20., geometry, theme, [], size);
            assert!(view
                .layout(0)
                .unwrap()
                .items
                .iter()
                .any(|item| matches!(item, Item::Image { .. })));
        }
    }
}

#[test]
fn inline_question_scrolls_to_wrapped_choices_only_on_interaction() {
    use paper_ui::sheet::{QuestionInput, QuestionWidget};
    let mut viewport = Viewport::default();
    let geometry = Geometry {
        width: 18,
        cell: [8, 16],
    };
    let mut blocks = vec![
        markdown(1, "Context"),
        block(
            2,
            Content::Question(QuestionWidget {
                title: "Question 1 of 1".into(),
                prompt: "Which item?".into(),
                input: QuestionInput::Choices {
                    items: (0..20)
                        .map(|i| format!("Long wrapped choice {i}"))
                        .collect(),
                    selected: 0,
                    checked: None,
                },
            }),
        ),
    ];
    for choice in [0, 19, 9] {
        let Content::Question(QuestionWidget {
            input: QuestionInput::Choices { selected, .. },
            ..
        }) = &mut blocks[1].content
        else {
            unreachable!()
        };
        *selected = choice;
        viewport.reveal_question(1);
        viewport.measure(&blocks, 10.0, geometry, Theme::LIGHT, [1], |_| None);
        let hit = viewport
            .layout(1)
            .unwrap()
            .hits
            .iter()
            .find(|h| h.action == Action::Choice(choice))
            .unwrap();
        let top = viewport.y(1) + hit.bounds[1];
        assert!(
            top >= 0.0 && top + hit.bounds[3] <= 10.0,
            "choice {choice} at {top}"
        );
    }
    viewport.scroll_to(0.0, &blocks);
    viewport.measure(&blocks, 10.0, geometry, Theme::LIGHT, [], |_| None);
    assert_eq!(viewport.scroll(), 0.0);
}

fn ascii_layout(markdown_text: &str, width: usize) -> Layout {
    Layout::build(
        &markdown(1, markdown_text),
        true,
        Geometry {
            width,
            cell: [10, 22],
        },
        Theme::DARK,
        &|_| panic!("ASCII diagram requested a bitmap"),
    )
}

#[test]
fn ascii_reconstructs_qwen_boxes_and_keeps_source_searchable() {
    let source="+---------+   push    +--------------+    pop    +----------+\n| Producer |--------->|  Bounded      |--------->| Consumer |\n|          |          |  Buffer (N)   |          |          |\n+---------+          +--------------+          +----------+\n";
    let body = format!("```ascii\n{source}```");
    for width in [40, 110] {
        let layout = ascii_layout(&body, width);
        assert_eq!(layout.code, [source]);
        assert_eq!(
            layout
                .items
                .iter()
                .filter(|i| matches!(i, Item::Draw(Draw::Rect { .. })))
                .count(),
            3
        );
        assert_eq!(
            layout
                .items
                .iter()
                .filter(|i| matches!(i, Item::Draw(Draw::Path { stroke: None, .. })))
                .count(),
            2
        );
        assert!(shape(&layout).iter().any(|(s, ..)| s == "Buffer (N)"));
        let text = Layout::search_source(
            &markdown(1, &body),
            Geometry {
                width,
                cell: [10, 22],
            },
        );
        assert!(text.contains("Producer"));
        for item in &layout.items {
            if let Item::Draw(Draw::Path { points, .. }) = item {
                assert!(points.iter().all(|[x, y]| *x >= 0.
                    && *x <= width as f32
                    && *y >= 0.
                    && *y <= layout.height));
            }
        }
    }
}

#[test]
fn ascii_connects_unicode_and_preserves_wide_labels_and_punctuation() {
    let view = ascii_layout(
        "```ASCII\n┌──────┐\n│ 東京 │──▶ (N)\n├──────┤\n│ A-B  │\n└──────┘\n```",
        80,
    );
    assert_eq!(
        view.items
            .iter()
            .filter(|i| matches!(i, Item::Draw(Draw::Rect { .. })))
            .count(),
        2
    );
    assert_eq!(
        shape(&view)
            .iter()
            .map(|(s, ..)| s.as_str())
            .collect::<Vec<_>>(),
        ["東京", "(N)", "A-B"]
    );
    assert_eq!(
        view.items
            .iter()
            .filter(|i| matches!(
                i,
                Item::Draw(Draw::Path {
                    stroke: Some(_),
                    ..
                })
            ))
            .count(),
        6
    );
}

#[test]
fn ascii_traces_levels_and_leaves_incomplete_or_unmarked_source_alone() {
    let body = r"clk  __/‾‾‾\______/‾‾‾\______
data ====XXXX====XXXX========";
    let view = ascii_layout(&format!("```ascii\n{body}\n```"), 80);
    assert_eq!(
        shape(&view)
            .iter()
            .map(|(s, ..)| s.as_str())
            .collect::<Vec<_>>(),
        ["clk", "data"]
    );
    for raw in [
        format!("```ascii\n{body}\n"),
        format!("```\n{body}\n```"),
        "```ascii\nplain text\n```".into(),
        format!("```ascii\n{}\n```", "-".repeat(241)),
    ] {
        assert!(!ascii_layout(&raw, 80)
            .items
            .iter()
            .any(|i| matches!(i, Item::Draw(Draw::Path { .. }))));
    }
}

#[test]
fn ascii_traces_arrowhead_below_a_label() {
    let view = ascii_layout(
        "```ascii\n       |\n       |\nindex selects SET 3\n       v\n```",
        80,
    );
    let labels = shape(&view);
    assert!(labels
        .iter()
        .any(|(text, ..)| text == "index selects SET 3"));
    assert!(!labels.iter().any(|(text, ..)| text == "v"));
    let paths: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Draw(Draw::Path { color, stroke, .. }) => Some((*color, stroke.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0].0, paths[1].0);
    assert_ne!(paths[0].1, paths[1].1);
}

#[test]
fn horizontal_bars_keep_labels_and_relative_lengths() {
    let source = "Build duration (seconds, lower is better)

Cold S3       ███████████████████████████████████████  39.06
Cold local    ██████████████████████████████████████   37.74
No cache      ██████████████████████████████           29.71
Warm S3       ███████████                              11.22
Warm local    ███████████                              10.69
Warm target   █                                         0.83";
    for body in [
        source.to_string(),
        source.replace("\n\n", "\n"),
        format!("```ascii\n{source}\n```"),
        format!("```\n{source}\n```"),
    ] {
        let view = ascii_layout(&body, 40);
        let widths: Vec<_> = view
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Draw(Draw::Rect { bounds, color }) if *color == Theme::DARK.accent => {
                    Some(bounds[2])
                }
                _ => None,
            })
            .collect();
        assert_eq!(widths.len(), 6);
        assert!(widths[3] > widths[4]);
        assert!((widths[0] * 0.83 / 39.06 - widths[5]).abs() < 0.01);
        assert!(shape(&view).iter().any(|(s, ..)| s == "Warm target"));
        assert!(shape(&view).iter().any(|(s, ..)| s == "0.83"));
    }
}

#[test]
fn display_math_preserves_tex_and_centers_the_preview() {
    use paper_ui::layout::{diagram_source, Diagram};
    let formula = r"t_{\max,\text{day}} = \min(8000,\ t_\text{base}\cdot 2^{2.5})";
    let geometry = Geometry {
        width: 80,
        cell: [10, 22],
    };
    for source in [
        format!("Daytime:\n\\[\n{formula}\n\\]\nNext"),
        format!("$$ {formula} $$"),
        format!("```latex\n{formula}\n```"),
        format!("```math\n{formula}\n```"),
    ] {
        let block = markdown(1, source);
        let view = Layout::build(&block, true, geometry, Theme::DARK, &|path| {
            let (kind, tex, dark) = diagram_source(path).unwrap();
            assert_eq!(kind, Diagram::Math);
            assert!(dark);
            assert_eq!(tex.trim(), formula);
            Some([670, 84])
        });
        assert!(view.items.iter().any(|item| matches!(item, Item::Image {bounds:[x,_,w,h],..} if *x>0. && (2.*x+w-80.).abs()<0.01 && *h>1.)));
        assert!(Text::new(Layout::search_source(&block, geometry))
            .matches("base")
            .next()
            .is_some());
    }
    for source in [
        "\\[\nx",
        "$$x",
        "```math\nx",
        "Costs $3 and $4",
        "```rust\n$$x$$\n```",
        "incomplete $x",
    ] {
        assert!(ascii_layout(source, 80).image_sizes.is_empty());
    }
}

#[test]
fn inline_equations_flow_with_links_and_search() {
    use paper_ui::layout::{diagram_source, Diagram};
    let geometry = Geometry {
        width: 60,
        cell: [10, 20],
    };
    let block = markdown(
        1,
        r"Try \( x_{i} \) and [$\frac{a}{b}$](https://example.org) here.",
    );
    let image = |path: &str| {
        let (kind, tex, dark) = diagram_source(path).unwrap();
        assert_eq!(kind, Diagram::InlineMath);
        assert!(!dark);
        Some(match tex {
            "x_{i}" => [60, 46],
            r"\frac{a}{b}" => [58, 90],
            _ => panic!("{tex}"),
        })
    };
    let view = Layout::build(&block, true, geometry, Theme::LIGHT, &image);
    let bounds: Vec<_> = view
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Image { bounds, .. } => Some(*bounds),
            _ => None,
        })
        .collect();
    assert_eq!(bounds.len(), 2, "{:?}", shape(&view));
    assert_eq!(bounds[0][0], 4.);
    assert!(bounds[1][3] > 1.);
    assert_eq!(view.hits[0].bounds, bounds[1]);
    let center = bounds[1][1] + bounds[1][3] / 2.;
    for item in &view.items {
        if let Item::Draw(Draw::Text { at, .. }) = item {
            assert!((at[1] + 0.5 - center).abs() < 0.001);
        }
    }
    let source = Layout::search_source(&block, geometry);
    assert!(source.contains(r"Try x_{i} and \frac{a}{b} here."));
    let matched = Text::new(source).matches("frac").next().unwrap();
    let mut viewport = Viewport::default();
    let blocks = [block];
    viewport.set_search(Some((0, matched)), &blocks);
    viewport.measure(&blocks, 10., geometry, Theme::LIGHT, [0], image);
    assert_eq!(viewport.match_bounds().next().unwrap()[2], bounds[1][2]);
}

#[test]
fn inline_math_wraps_atomically_and_leaves_literals_alone() {
    for source in [
        r"Cost $3 and $4",
        r"Cost $5-$10",
        r"\$x\$",
        r"`$x$ \(y\)`",
        "~~~\n\\(x\\) $x$\n~~~",
        r"\\(not math\\)",
        r"incomplete \(x",
        r"see [link](https://example.com/$x$)",
    ] {
        assert!(ascii_layout(source, 80).image_sizes.is_empty(), "{source}");
    }
    for source in [r"Word $a + b$.", r"Word \(a + b\)."] {
        let view = Layout::build(
            &markdown(1, source),
            true,
            Geometry {
                width: 7,
                cell: [10, 20],
            },
            Theme::DARK,
            &|_| Some([125, 50]),
        );
        assert!(view.items.iter().any(
            |item| matches!(item, Item::Image{bounds:[x,y,w,_],..} if *x==0. && *y>=1. && *w<=7.)
        ));
    }
}

#[test]
fn ascii_diagonals_join_timing_levels_at_both_ends() {
    let source = r"Диафрагма          ──────────╲                ╱──────────
                              ╲______________╱
Базовая выдержка   ─────────╲                  ╱─────────
                             ╲________________╱";
    for sketch in [
        source.to_owned(),
        source
            .replace('╲', "\\")
            .replace('╱', "/")
            .replace('─', "-"),
    ] {
        for width in [40, 100] {
            let view = ascii_layout(&format!("```ascii\n{sketch}\n```"), width);
            assert_eq!(
                shape(&view)
                    .into_iter()
                    .map(|(s, ..)| s)
                    .collect::<Vec<_>>(),
                ["Диафрагма", "Базовая выдержка"]
            );
            let mut lines: Vec<_> = view
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Draw(Draw::Path {
                        points,
                        color,
                        stroke: Some(_),
                    }) => {
                        assert_eq!(*color, Theme::DARK.accent);
                        Some(points)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(lines.len(), 10);
            lines.sort_by(|a, b| a[0][1].min(a[1][1]).total_cmp(&b[0][1].min(b[1][1])));
            for curve in lines.chunks_mut(5) {
                curve.sort_by(|a, b| a[0][0].total_cmp(&b[0][0]));
                for pair in curve.windows(2) {
                    assert_eq!(pair[0][1], pair[1][0]);
                }
                assert!(curve[1][1][1] > curve[1][0][1]);
                assert!(curve[3][1][1] < curve[3][0][1]);
            }
        }
    }
}

#[test]
fn ascii_diagonals_preserve_slashes_in_labels() {
    let view = ascii_layout(
        "```ascii\n╲  /   a/b\n ╲/     c/d\nfoo__bar  C:\\tmp\n```",
        80,
    );
    let text = shape(&view)
        .into_iter()
        .map(|(s, ..)| s)
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(text, "a/b c/d foo__bar  C:\\tmp");
    assert_eq!(
        view.items
            .iter()
            .filter(|item| matches!(item, Item::Draw(Draw::Path { .. })))
            .count(),
        2
    );
}

#[test]
fn ascii_optical_axis_meets_focus_plane_and_road_is_continuous() {
    let source = r"```ascii
     Camera
       ●
        \  \
         \   \       Optical axis
          \    \
           \     \           Focus plane
            \      \             /
             \       \          /
              \        \       /
               \         \    /
                \          \ /
                 \          /
  ────────────────\────────/──────────────────── Road
                   Near   Sharpest       Far
                                          ↑
                                      Stop line
```";
    for width in [36, 80] {
        let view = ascii_layout(source, width);
        let mut lines: Vec<_> = view
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Draw(Draw::Path {
                    points,
                    stroke: Some(_),
                    ..
                }) => Some(points),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 4);
        lines.sort_by(|a, b| a[0][0].total_cmp(&b[0][0]));
        let [road, ray, axis, plane] = lines[..] else {
            unreachable!()
        };
        assert_eq!(road[0][1], road[1][1]);
        assert_eq!(ray[1][1], road[0][1]);
        assert_eq!(plane[0][1], road[0][1]);
        let dx = axis[1][0] - axis[0][0];
        let dy = axis[1][1] - axis[0][1];
        assert!((dx - 2. * dy).abs() < 0.001);
        assert!((axis[1][0] + axis[1][1] - plane[0][0] - plane[0][1]).abs() < 0.001);
        assert!(shape(&view).iter().all(|(s, ..)| !s.contains(['/', '\\'])));
        assert!(shape(&view)
            .iter()
            .any(|(s, ..)| s.contains("Optical axis")));
    }
}

#[test]
fn ascii_wide_steps_need_three_aligned_marks() {
    let view = ascii_layout("```ascii\n      ╱\n   ╱\n╱\n\n /\n/\n```", 80);
    assert_eq!(
        view.items
            .iter()
            .filter(|item| matches!(item, Item::Draw(Draw::Path { .. })))
            .count(),
        2
    );
    assert!(shape(&view).is_empty());
    let literal = ascii_layout("```ascii\n      /\n   /\n```", 80);
    assert!(!literal
        .items
        .iter()
        .any(|item| matches!(item, Item::Draw(Draw::Path { .. }))));
}

#[test]
fn ascii_focus_bands_blend_through_labels_and_preserve_legend() {
    let source = "```ascii\n░░░░░░░░░░░░░\n▓▓▓▓▓▓▓▓▓▓▓▓▓\n██STOP LINE██\n▓▓▓▓▓▓▓▓▓▓▓▓▓\n░░░░░░░░░░░░░\n\n█ Best  ▓ Good  ░ Fair\n```";
    let geometry = Geometry {
        width: 80,
        cell: [10, 22],
    };
    let block = markdown(1, source);
    assert!(Layout::search_source(&block, geometry).contains("██STOP LINE██"));
    for theme in [Theme::LIGHT, Theme::DARK] {
        let view = Layout::build(&block, true, geometry, theme, &|_| None);
        let mut bands = Vec::new();
        let mut keys = Vec::new();
        for item in &view.items {
            if let Item::Draw(Draw::Rect { bounds, color }) = item {
                if bounds[2] < 2. {
                    keys.push(*color);
                } else {
                    bands.push((*bounds, *color));
                }
            }
        }
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[0], theme.accent);
        assert!(bands.len() > 10);
        assert_eq!(bands[0].1, keys[2]);
        for pair in bands.windows(2) {
            assert_eq!(pair[0].0[2], pair[1].0[2]);
            let overlap = pair[0].0[1] + pair[0].0[3] - pair[1].0[1];
            assert!((-0.001..0.08).contains(&overlap));
        }
        assert!(bands
            .iter()
            .map(|b| b.1)
            .eq(bands.iter().rev().map(|b| b.1)));
        assert!(view.items.iter().any(|i|matches!(i,Item::Draw(Draw::Text{text,color,..}) if text=="STOP LINE" && *color==theme.paper)));
        assert!(shape(&view)
            .iter()
            .all(|(s, ..)| !s.contains(['░', '▓', '█'])));
    }
}

#[test]
fn ascii_discrete_shading_merges_runs_without_interpolation() {
    let view = ascii_layout("```ascii\n░░░░\n▒▒▒\n▓▓▓▓\n████\n```", 80);
    let colors: Vec<_> = view
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Draw(Draw::Rect { color, .. }) => Some(color[0]),
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 4);
    assert!(colors.windows(2).all(|p| p[0] < p[1]));
}

#[test]
fn bold_boundaries_keep_punctuation_and_sentence_spacing() {
    let source = "We left off after completing **5.A.11 and 5.A.12**, with both sets.\n\nWe had reached a pretty good point: **we found a small set of processing configurations that covers all 20 eligible images.** The next challenge.";
    let layout = Layout::build(
        &markdown(1, source),
        true,
        Geometry {
            width: 180,
            cell: [10, 20],
        },
        Theme::LIGHT,
        &|_| None,
    );
    let anchor = |prefix: &str, bold: bool, aligned_right: bool| {
        layout
            .items
            .iter()
            .find_map(|item| match item {
                Item::Draw(Draw::Text {
                    text,
                    at,
                    font,
                    right,
                    ..
                }) if text.starts_with(prefix)
                    && (*font & 1 != 0) == bold
                    && *right == aligned_right =>
                {
                    Some(*at)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing anchor for {prefix}"))
    };
    assert_eq!(anchor("5.A.12", true, true), anchor(", with", false, false));
    let [x, y] = anchor("completing ", false, false);
    assert_eq!(
        anchor("5.A.11", true, false),
        [x + "completing ".len() as f32, y]
    );
    let [x, y] = anchor("images.", true, false);
    assert_eq!(
        anchor(" The next", false, false),
        [x + "images.".len() as f32, y]
    );
    assert!(shape(&layout)
        .iter()
        .any(|(word, _, _)| word == "configurations "));
}
