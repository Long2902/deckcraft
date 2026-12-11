//! Synthetic interactive sequences must keep one step per click across a save.

use std::io::{Cursor, Read};
use std::sync::Arc;

use deckcraft_geom::Xfrm;
use deckcraft_model::anim::{AnimStart, Animation, TextBuild};
use deckcraft_model::text::TextBody;
use deckcraft_model::{Presentation, Shape, ShapeId, defaults};

fn deck() -> Presentation {
    let mut p = defaults::new_presentation(None);
    let shapes: Vec<_> = ["Button", "Other button", "Content"]
        .into_iter()
        .map(|name| Shape {
            id: ShapeId(p.alloc_id().expect("id")),
            name: name.into(),
            xfrm: Some(Xfrm::new(40.0, 40.0, 200.0, 100.0)),
            text: Some(TextBody::from_text("First\nSecond\nThird")),
            ..Default::default()
        })
        .collect();
    Arc::make_mut(&mut p.slides[0]).shapes = shapes;
    p
}

fn round(p: &Presentation) -> Presentation {
    deckcraft_pptx::import(&deckcraft_pptx::export(p).expect("export")).expect("import")
}

fn slide_xml(p: &Presentation) -> String {
    let bytes = deckcraft_pptx::export(p).expect("export");
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
    let mut xml = String::new();
    z.by_name("ppt/slides/slide1.xml").expect("slide").read_to_string(&mut xml).expect("xml");
    xml
}

#[test]
fn triggered_click_steps_survive_import_edit_save_reopen() {
    use AnimStart::{AfterPrevious, OnClick, WithPrevious};
    let mut p = deck();
    let ids: Vec<_> = p.slides[0].shapes.iter().map(|s| s.id).collect();
    let starts = [OnClick, WithPrevious, AfterPrevious, OnClick, WithPrevious, OnClick];
    for (i, start) in starts.into_iter().enumerate() {
        Arc::make_mut(&mut p.slides[0]).animations.push(Animation {
            shape: ids[2],
            trigger: Some(ids[0]),
            start,
            effect: "appear".into(),
            delay_ms: i as u32 * 100,
            ..Default::default()
        });
    }
    // An independent button and the main sequence must not borrow this button's steps.
    for trigger in [Some(ids[1]), None] {
        for start in [OnClick, AfterPrevious, OnClick] {
            Arc::make_mut(&mut p.slides[0]).animations.push(Animation { shape: ids[2], trigger, start, ..Default::default() });
        }
    }
    let mut q = round(&p);
    for pass in 0..2 {
        for trigger in [Some(ids[0]), Some(ids[1]), None] {
            let state = |deck: &Presentation| {
                deck.slides[0].animations.iter().filter(|a| a.trigger == trigger).map(|a| (a.start, a.delay_ms)).collect::<Vec<_>>()
            };
            assert_eq!(state(&q), state(&p), "trigger {trigger:?}, pass {pass}");
        }
        assert_eq!(q.slides[0].animations.len(), p.slides[0].animations.len());
        Arc::make_mut(&mut q.slides[0]).shapes[2].name = "Edited content".into();
        q = round(&q);
    }
    let xml = slide_xml(&p);
    assert_eq!(xml.matches("nodeType=\"interactiveSeq\"").count(), 2);
    assert_eq!(xml.matches("nodeType=\"clickEffect\"").count(), 7);
    // The first step in each interactive sequence begins at zero; subsequent steps wait.
    assert_eq!(xml.matches("delay=\"indefinite\"").count(), 5);
}

#[test]
fn triggered_paragraph_build_keeps_a_click_for_each_paragraph() {
    let mut p = deck();
    let ids: Vec<_> = p.slides[0].shapes.iter().map(|s| s.id).collect();
    Arc::make_mut(&mut p.slides[0]).animations =
        vec![Animation { shape: ids[2], trigger: Some(ids[0]), text_build: TextBuild::ByParagraph, start: AnimStart::OnClick, ..Default::default() }];
    for q in [p.clone(), round(&p)] {
        let xml = slide_xml(&q);
        assert_eq!(xml.matches("nodeType=\"clickEffect\"").count(), 3);
        assert_eq!(xml.matches("delay=\"indefinite\"").count(), 2);
        let back = round(&q);
        assert_eq!(back.slides[0].animations.len(), 1);
        assert_eq!(back.slides[0].animations[0].text_build, TextBuild::ByParagraph);
        assert_eq!(back.slides[0].animations[0].trigger, Some(ids[0]));
    }
}

#[test]
fn interactive_seq_reads_multiple_stcond_and_nextcond_fallback() {
    let mut p = deck();
    let ids: Vec<_> = p.slides[0].shapes.iter().map(|s| s.id).collect();
    Arc::make_mut(&mut p.slides[0]).animations = vec![
        Animation { shape: ids[2], trigger: Some(ids[0]), effect: "fade".into(), ..Default::default() },
        Animation { shape: ids[2], trigger: Some(ids[1]), effect: "appear".into(), ..Default::default() },
    ];
    let bytes = deckcraft_pptx::export(&p).expect("export");

    // Rewrite slide1.xml so the first interactiveSeq has an extra delay="indefinite" cond BEFORE
    // the evt="onClick" cond in stCondLst, and the second interactiveSeq only has its trigger in nextCondLst.
    let mut src = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
    let mut out_zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for i in 0..src.len() {
        let mut f = src.by_index(i).expect("entry");
        let name = f.name().to_string();
        let mut data = Vec::new();
        f.read_to_end(&mut data).expect("read");
        if name == "ppt/slides/slide1.xml" {
            let mut xml = String::from_utf8(data).expect("utf8");
            // Case 1: prepend a delay="indefinite" cond inside the first interactiveSeq's stCondLst.
            let first_needle = format!(
                "<p:stCondLst><p:cond evt=\"onClick\" delay=\"0\"><p:tgtEl><p:spTgt spid=\"{}\"/></p:tgtEl></p:cond></p:stCondLst>",
                ids[0].0
            );
            let first_repl = format!(
                "<p:stCondLst><p:cond delay=\"indefinite\"/><p:cond evt=\"onClick\" delay=\"0\"><p:tgtEl><p:spTgt spid=\"{}\"/></p:tgtEl></p:cond></p:stCondLst>",
                ids[0].0
            );
            assert!(xml.contains(&first_needle), "{xml}");
            xml = xml.replacen(&first_needle, &first_repl, 1);

            // Case 2: strip spTgt from the second interactiveSeq's stCondLst so reader falls back to nextCondLst.
            let second_needle = format!(
                "<p:stCondLst><p:cond evt=\"onClick\" delay=\"0\"><p:tgtEl><p:spTgt spid=\"{}\"/></p:tgtEl></p:cond></p:stCondLst>",
                ids[1].0
            );
            assert!(xml.contains(&second_needle), "{xml}");
            xml = xml.replacen(&second_needle, "<p:stCondLst><p:cond delay=\"indefinite\"/></p:stCondLst>", 1);
            data = xml.into_bytes();
        }
        out_zip.start_file(&name, opts).expect("start");
        std::io::Write::write_all(&mut out_zip, &data).expect("write");
    }
    let modified = out_zip.finish().expect("finish").into_inner();
    let imported = deckcraft_pptx::import(&modified).expect("import");
    assert_eq!(imported.slides[0].animations.len(), 2);
    assert_eq!(imported.slides[0].animations[0].trigger, Some(ids[0]));
    assert_eq!(imported.slides[0].animations[1].trigger, Some(ids[1]));
}

#[test]
fn video_cmedianode_show_when_stopped_and_autoplay_roundtrip_is_idempotent() {
    use deckcraft_model::{MediaClip, ShapeKind};

    let mut p = deck();
    let media_id = p.add_media("demo.mp4", "video/mp4", b"\x00\x00\x00\x18ftypmp42fake".to_vec()).expect("media");
    let audio_id = p.add_media("narration.wav", "audio/wav", b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec()).expect("audio");
    let vid_id = ShapeId(p.alloc_id().expect("id"));
    let aud_id = ShapeId(p.alloc_id().expect("id"));
    let btn_id = p.slides[0].shapes[0].id;

    Arc::make_mut(&mut p.slides[0]).shapes.push(Shape {
        id: vid_id,
        name: "Demo Video".into(),
        xfrm: Some(Xfrm::new(100.0, 100.0, 320.0, 180.0)),
        kind: ShapeKind::Media(MediaClip {
            media: media_id,
            video: true,
            volume: 0.6,
            autoplay: true,
            loop_play: true,
            rewind: true,
            play_across_slides: false,
            hide_while_not_playing: true,
            full_screen: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    Arc::make_mut(&mut p.slides[0]).shapes.push(Shape {
        id: aud_id,
        name: "Bg Audio".into(),
        xfrm: Some(Xfrm::new(20.0, 20.0, 40.0, 40.0)),
        kind: ShapeKind::Media(MediaClip {
            media: audio_id,
            video: false,
            volume: 0.0,
            autoplay: false,
            play_across_slides: true,
            hide_while_not_playing: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    // Keep a normal OnClick animation alongside the autoplay video to ensure no interaction/duplication.
    Arc::make_mut(&mut p.slides[0]).animations.push(Animation {
        shape: btn_id,
        effect: "fade".into(),
        start: AnimStart::OnClick,
        ..Default::default()
    });

    let xml1 = slide_xml(&p);
    assert!(xml1.contains("<p:video fullScrn=\"1\">"), "{xml1}");
    assert!(xml1.contains("showWhenStopped=\"0\""), "{xml1}");
    assert!(xml1.contains("vol=\"60000\""), "{xml1}");
    assert!(xml1.contains("repeatCount=\"indefinite\""), "{xml1}");
    assert!(xml1.contains("fill=\"remove\""), "{xml1}");
    assert!(xml1.contains("cmd=\"playFrom(0.0)\""), "{xml1}");
    assert!(xml1.contains("<p:audio><p:cMediaNode mute=\"1\" numSld=\"999\" showWhenStopped=\"0\">"), "{xml1}");

    let q1 = round(&p);
    let q2 = round(&q1);
    for q in [&q1, &q2] {
        // Synthetic autoplay entry must be absorbed; only the explicit fade animation remains.
        assert_eq!(q.slides[0].animations.len(), 1);
        assert_eq!(q.slides[0].animations[0].effect, "fade");
        assert_eq!(q.slides[0].animations[0].start, AnimStart::OnClick);

        let vid = deckcraft_model::find_shape(&q.slides[0].shapes, vid_id).expect("vid");
        let ShapeKind::Media(vc) = &vid.kind else { panic!("expected video clip") };
        assert!(vc.video);
        assert!(vc.autoplay);
        assert!(vc.hide_while_not_playing);
        assert!(vc.full_screen);
        assert!(vc.loop_play);
        assert!(vc.rewind);
        assert!((vc.volume - 0.6).abs() < 1e-4, "vol={}", vc.volume);

        let aud = deckcraft_model::find_shape(&q.slides[0].shapes, aud_id).expect("aud");
        let ShapeKind::Media(ac) = &aud.kind else { panic!("expected audio clip") };
        assert!(!ac.video);
        assert!(!ac.autoplay);
        assert!(ac.hide_while_not_playing);
        assert!(ac.play_across_slides);
        assert!(ac.volume <= 1e-4, "vol={}", ac.volume);
    }
    assert_eq!(slide_xml(&q1), slide_xml(&q2), "save -> reload -> save -> reload must be byte-identical for slide XML");
}

#[test]
fn transition_sound_name_survives_export_import_export_roundtrip() {
    use deckcraft_model::anim::Transition;

    let mut p = deck();
    let snd_id = p.add_media("Applause.wav", "audio/wav", b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec()).expect("sound");
    Arc::make_mut(&mut p.slides[0]).transition =
        Some(Transition { kind: "fade".into(), duration_ms: 700, sound: Some(snd_id), sound_loop: true, ..Default::default() });

    let xml1 = slide_xml(&p);
    assert!(xml1.contains("name=\"Applause.wav\""), "{xml1}");

    let q1 = round(&p);
    let tr1 = q1.slides[0].transition.as_ref().expect("transition");
    let mid1 = tr1.sound.expect("sound media id");
    assert!(tr1.sound_loop);
    assert_eq!(q1.media(mid1).map(|m| m.name.as_str()), Some("Applause.wav"));

    let xml2 = slide_xml(&q1);
    assert!(xml2.contains("name=\"Applause.wav\""), "{xml2}");
    assert_eq!(xml1, xml2, "transition sound slide XML must survive export -> import -> export identically");
}

#[test]
fn post_click_media_play_does_not_become_autoplay_and_triggered_replay_coexists_with_autoplay() {
    use deckcraft_model::anim::AnimClass;
    use deckcraft_model::{MediaClip, ShapeKind};

    let mut p = deck();
    let btn_id = p.slides[0].shapes[0].id;
    let m1 = p.add_media("postclick.mp4", "video/mp4", b"\x00\x00\x00\x18ftypmp42fake1".to_vec()).expect("m1");
    let m2 = p.add_media("autowithreplay.mp4", "video/mp4", b"\x00\x00\x00\x18ftypmp42fake2".to_vec()).expect("m2");
    let v_post = ShapeId(p.alloc_id().expect("id"));
    let v_auto = ShapeId(p.alloc_id().expect("id"));

    Arc::make_mut(&mut p.slides[0]).shapes.push(Shape {
        id: v_post,
        name: "Post-Click Video".into(),
        xfrm: Some(Xfrm::new(40.0, 40.0, 200.0, 120.0)),
        kind: ShapeKind::Media(MediaClip { media: m1, video: true, autoplay: false, ..Default::default() }),
        ..Default::default()
    });
    Arc::make_mut(&mut p.slides[0]).shapes.push(Shape {
        id: v_auto,
        name: "Autoplay With Replay".into(),
        xfrm: Some(Xfrm::new(260.0, 40.0, 200.0, 120.0)),
        kind: ShapeKind::Media(MediaClip { media: m2, video: true, autoplay: true, ..Default::default() }),
        ..Default::default()
    });
    Arc::make_mut(&mut p.slides[0]).animations = vec![
        // Click 1: fade button + simultaneously play v_post (must NOT become slide-start autoplay!).
        Animation { shape: btn_id, effect: "fade".into(), start: AnimStart::OnClick, ..Default::default() },
        Animation {
            shape: v_post,
            class: AnimClass::Media,
            effect: "play".into(),
            start: AnimStart::WithPrevious,
            preset_id: Some(1),
            ..Default::default()
        },
        // Triggered replay of v_auto on clicking btn_id (must NOT suppress v_auto's slide-start autoplay!).
        Animation {
            shape: v_auto,
            class: AnimClass::Media,
            effect: "play".into(),
            start: AnimStart::OnClick,
            trigger: Some(btn_id),
            preset_id: Some(1),
            ..Default::default()
        },
    ];

    let q1 = round(&p);
    let q2 = round(&q1);
    for q in [&q1, &q2] {
        let ShapeKind::Media(post_clip) = &deckcraft_model::find_shape(&q.slides[0].shapes, v_post).expect("v_post").kind else {
            panic!("expected media");
        };
        assert!(!post_clip.autoplay, "post-OnClick WithPrevious play must NOT set autoplay=true");

        let ShapeKind::Media(auto_clip) = &deckcraft_model::find_shape(&q.slides[0].shapes, v_auto).expect("v_auto").kind else {
            panic!("expected media");
        };
        assert!(auto_clip.autoplay, "triggered replay play must NOT suppress slide-start autoplay");

        // All 3 explicit animations must survive (fade, post-click play of v_post, triggered replay of v_auto),
        // while the synthetic slide-start autoplay for v_auto is absorbed cleanly.
        assert_eq!(q.slides[0].animations.len(), 3, "{:?}", q.slides[0].animations);
        assert!(q.slides[0].animations.iter().any(|a| a.shape == v_post && a.class == AnimClass::Media && a.effect == "play" && a.trigger.is_none()));
        assert!(
            q.slides[0]
                .animations
                .iter()
                .any(|a| a.shape == v_auto && a.class == AnimClass::Media && a.effect == "play" && a.trigger == Some(btn_id))
        );
    }
    assert_eq!(slide_xml(&q1), slide_xml(&q2));
}
