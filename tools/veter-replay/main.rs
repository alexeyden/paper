//! Isolated replay against Veter's host engine. No Veter source is included.
use std::io::{self, Read};
use veter_host::vge::{
    VgeEngine,
    codec::Point,
    command::{
        Align, Command, CreateElementBody, DrawCmd, OriginAnchor, Retention, UploadImageBody,
    },
    drive_terminal_stage,
    encode::build_envelope,
    frame::REQ_ID_NO_RESPONSE,
};

fn main() {
    let mode = std::env::args().nth(1).expect("replay mode");
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).unwrap();
    let mut engine = VgeEngine::new((9, 20), 1.0);
    let mut terminal = vt100::Parser::new(30, 80, 0);
    let shell_path = "/tmp/paper-replay-hidden.txt";
    terminal.process(format!("{shell_path}\r\n").as_bytes());
    let seeded = build_envelope(&[
        (
            Command::CreateElement(CreateElementBody {
                id: "foreign.sheet".into(),
                commands: Vec::new(),
                origin: Point { x: 0.0, y: 0.0 },
                size: None,
                draw_order: -1,
                is_visible: true,
                transform: None,
                parent: None,
                anchor: OriginAnchor::Viewport,
            }),
            REQ_ID_NO_RESPONSE,
        ),
        (
            Command::UploadImage(UploadImageBody {
                id: "foreign.image".into(),
                encoding: 1,
                retention: Retention::Manual,
                width: 1,
                height: 1,
                total_bytes: 4,
                chunk_offset: 0,
                is_last: true,
                data: vec![0, 0, 0, 255],
            }),
            REQ_ID_NO_RESPONSE,
        ),
    ]);
    drive_terminal_stage(&mut engine, &mut terminal, &seeded, None);
    drive_terminal_stage(&mut engine, &mut terminal, &bytes, None);

    let elements = engine.state.top_level_sorted();
    let images = &engine.state.shared.images;
    assert!(images.contains_key("foreign.image"));
    let cleaned = mode == "cleaned";
    assert_eq!(terminal.screen().alternate_screen(), !cleaned);
    assert_eq!(terminal.screen().contents().contains(shell_path), cleaned);
    match mode.as_str() {
        "login" => {
            let [_, chrome] = elements.as_slice() else {
                panic!("expected the login sheet");
            };
            assert!(chrome.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, .. } if text.contains("Waiting for browser sign-in"))));
        }
        "peers" => {
            let [sheet, chrome] = elements.as_slice() else {
                panic!("expected the peer sheet and its composer");
            };
            assert!(sheet.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, .. } if text.contains("Peer delivery"))));
            assert!(chrome.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, .. } if text.contains("unsent draft"))));
        }
        "cleaned" => {
            assert_eq!(elements.len(), 1);
            assert_eq!(elements[0].id.as_deref(), Some("foreign.sheet"));
            assert_eq!(images.len(), 1);
        }
        "visible" => {
            let [sheet, chrome] = elements.as_slice() else {
                panic!("expected the transcript and its composer");
            };
            assert!(sheet.is_visible && chrome.is_visible);
            assert!(sheet.id.as_deref().unwrap().ends_with(".sheet"));
            assert!(chrome.id.as_deref().unwrap().ends_with(".chrome"));
            assert!(sheet.draw_order < chrome.draw_order);
            assert_eq!(sheet.clip_size, Some(Point { x: 80.0, y: 27.0 }));
            assert_eq!(chrome.clip_size, Some(Point { x: 80.0, y: 30.0 }));
            assert!(sheet.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, font_scale, .. } if text == "Report" && *font_scale == 1.8)));
            assert!(sheet.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, align: Align::Right, .. } if text == "42")));
            assert!(
                sheet
                    .commands
                    .iter()
                    .any(|draw| matches!(draw, DrawCmd::DrawImage {
                image_id, target_rect, ..
            } if images.contains_key(image_id) && target_rect.w == 2.0 && target_rect.h == 1.0))
            );
            assert!(chrome.commands.iter().any(|draw| matches!(draw,
                DrawCmd::DrawText { text, .. } if text == "Write a prompt")));
        }
        _ => panic!("unrecognized replay mode"),
    }
}
