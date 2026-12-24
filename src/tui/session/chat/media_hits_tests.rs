use super::tests::draw;
use super::*;
use crate::tui::session::segment::{HitKind, HitRegion};
use crate::tui::session::virtualizer::render_turn_cache;

/// The image slot a hit region addresses, if it is a media hit.
fn media_slot(hit: &HitRegion) -> Option<u16> {
    match hit.kind {
        HitKind::Media(slot) => Some(slot),
        HitKind::Body | HitKind::Title | HitKind::Code => None,
    }
}
fn image_attachment(sha: &str) -> shuvarie_llm::Attachment {
    shuvarie_llm::Attachment {
        kind: shuvarie_llm::AttachmentKind::Image,
        name: "shot.png".into(),
        media_type: "image/png".into(),
        size: 2048,
        sha256: sha.into(),
    }
}

/// A session with one user turn carrying one image, applied as the
/// chat's stored state (the committed-turn path of the inventory).
fn stored_chat_with_image() -> (Chat, shuvarie_core::Session) {
    let mut session = shuvarie_core::Session::new();
    session.push_user_with("look", vec![image_attachment("sha_media")]);
    let mut chat = Chat::new();
    chat.update(ChatMessage::Load {
        session: session.clone(),
    });
    (chat, session)
}

/// The turn's hit regions at the given width (mirrors the live env).
fn turn_hits(chat: &Chat, idx: Option<usize>, width: u16) -> Vec<HitRegion> {
    let diags = BTreeMap::new();
    let env = ChatEnv {
        lsp_diagnostics: &diags,
        rev: 0,
        media: &chat.media,
    };
    let turns = &chat.turns;
    let flight = &chat.in_flight;
    let (turn, turn_idx) = match idx {
        Some(i) => (&turns[i], i),
        None => (
            flight.as_ref().expect("in-flight turn present"),
            turns.len(),
        ),
    };
    render_turn_cache(
        turn,
        turn_idx,
        TurnFlags {
            in_flight: false,
            interrupted_marker: false,
        },
        width,
        &env,
        0,
    )
    .unwrap()
    .hits
}

#[test]
fn committed_image_inventory_orders_and_addresses() {
    let (mut chat, _) = stored_chat_with_image();
    assert!(chat.has_images());
    assert_eq!(
        chat.image_inventory(),
        vec![("sha_media".to_string(), "shot.png".to_string())]
    );
    // A committed turn is lazy until materialized; the viewport does it
    // when visible — the click path works on visible turns. But the
    // inventory addresses the stored session directly.
    chat.ensure_materialized(0);
    // Unloaded media renders the chip only: no image rows, no hits.
    assert!(
        turn_hits(&chat, Some(0), 60)
            .iter()
            .all(|hit| media_slot(hit).is_none())
    );
    // Loaded, the image rows stamp their hit region. A between-frames
    // pass fills the render entry after the arrival.
    chat.update(ChatMessage::MediaArrived {
        items: vec![(
            "sha_media".into(),
            Some(MediaBytes(media_png(48, 24).into())),
        )],
    });
    chat.width = 60;
    chat.ensure_media_renders();
    let hits = turn_hits(&chat, Some(0), 60);
    let media_hit = hits
        .iter()
        .find(|hit| media_slot(hit).is_some())
        .expect("the media segment stamps an image hit");
    assert_eq!(media_slot(media_hit), Some(0));
    // The hit's rows sit below the turn's header row(s): non-trivial.
    assert!(media_hit.end > media_hit.start);
    assert!(media_hit.start >= 1, "below the prompt text");
}

#[test]
fn click_on_an_image_region_opens_the_viewer_at_it() {
    let (mut chat, _) = stored_chat_with_image();
    // Materialize, then paint once cold (chip) — that first paint stores
    // chat.width for the executor pass, exactly as the real loop runs.
    chat.ensure_materialized(0);
    draw(&mut chat, 61, 20);
    chat.update(ChatMessage::MediaArrived {
        items: vec![(
            "sha_media".into(),
            Some(MediaBytes(media_png(48, 24).into())),
        )],
    });
    // The arrival bumped the materialized turn; the executor pass fills
    // the render entry, and the next paint rebuilds the cache warm.
    chat.ensure_media_renders();
    draw(&mut chat, 61, 20);
    let hits = turn_hits(&chat, Some(0), 60);
    let media_hit = hits
        .iter()
        .find(|hit| media_slot(hit).is_some())
        .expect("image hit stamped");
    // The mouse click maps through the painted frame's hit rows using
    // the pane rect the paint stored.
    let rect = chat.history_rect;
    let row = rect.y + u16::try_from(media_hit.start).unwrap();
    chat.update(ChatMessage::Mouse {
        kind: MouseKind::Down,
        column: rect.x + 2,
        row,
    });
    let effects = chat.update(ChatMessage::Mouse {
        kind: MouseKind::Up,
        column: rect.x + 2,
        row,
    });
    assert_eq!(
        effects.iter().find_map(|e| match e {
            ChatEffect::OpenMedia { turn, slot } => Some((*turn, *slot)),
            _ => None,
        }),
        Some((0, media_slot(media_hit).unwrap())),
        "the image click opens the viewer"
    );
    assert!(
        chat.take_effects().is_empty(),
        "draining empties the request"
    );
}

#[test]
fn live_turns_extend_the_inventory() {
    let (mut chat, _) = stored_chat_with_image();
    chat.update(ChatMessage::BeginUserTurn {
        content: "again".into(),
        attachments: vec![image_attachment("sha_live")],
    });
    chat.update(ChatMessage::MediaArrived {
        items: vec![(
            "sha_live".into(),
            Some(MediaBytes(media_png(48, 24).into())),
        )],
    });
    let inventory = chat.image_inventory();
    assert_eq!(
        inventory,
        vec![
            ("sha_media".to_string(), "shot.png".to_string()),
            ("sha_live".to_string(), "shot.png".to_string()),
        ]
    );
    // The live turn sits at stored_len; clicking its image maps through.
    // A between-frames pass fills its entry at the helpers' width first.
    chat.width = 60;
    chat.ensure_media_renders();
    let hits = turn_hits(&chat, Some(1), 60);
    let media_hit = hits
        .iter()
        .find(|hit| media_slot(hit).is_some())
        .expect("live turn stamps an image hit");
    let (pos, item) = chat
        .image_hit_item(1, media_slot(media_hit).unwrap())
        .expect("the live click maps into the gallery");
    assert_eq!(pos, 1);
    assert_eq!(item.0, "sha_live");
}

fn media_png(width: u32, height: u32) -> Vec<u8> {
    use image::ImageEncoder;
    use image::codecs::png::PngEncoder;
    let img = image::ImageBuffer::from_fn(width, height, |x, y| {
        image::Rgb([(x % 256) as u8, (y % 256) as u8, 90])
    });
    let mut out = Vec::new();
    PngEncoder::new(std::io::Cursor::new(&mut out))
        .write_image(img.as_raw(), width, height, image::ExtendedColorType::Rgb8)
        .unwrap();
    out
}

/// A user-pasted markdown table wider than the prompt block's inset text
/// width: every row — the bottom border last — must reach the frame. The
/// cached markdown's wrapped-row counts have to be built at the text width
/// the segment paints at, not at the outer content width, or the block
/// reserves too few rows and the table's tail is cut off (the text after it
/// landing where the table's body belongs).
#[test]
fn prompt_table_paints_every_row_inside_its_block() {
    let mut chat = Chat::new();
    chat.update(ChatMessage::BeginUserTurn {
        content: "| aaaaaa | bbbbbb | cccccc | dddddd |\n|---|---|---|---|\n| 1 | 2 | 3 | 4 |\n\nafter text".into(),
        attachments: Vec::new(),
    });
    chat.update(ChatMessage::StreamDone);

    // Width 39: 38 content columns, a 34-column inset text width, and a
    // 37-column table row that wraps inside the block.
    let buf = draw(&mut chat, 39, 20);
    let rows: Vec<String> = (0..20)
        .map(|y| {
            (0..39)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect();
    let all = rows.join("\n");
    assert!(all.contains("│ 1      │"), "the last table row: {all}");
    assert!(all.contains("└"), "the bottom border: {all}");
    assert!(
        rows.iter().position(|row| row.contains("after text"))
            > rows.iter().position(|row| row.contains("└")),
        "the following text stays below the table: {all}"
    );
}
