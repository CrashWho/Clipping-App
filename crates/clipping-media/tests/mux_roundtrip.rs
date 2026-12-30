//! Round-trip encoder → ring → MP4 → demux. Gira su Windows e Linux (CI), senza GPU:
//! il video usa l'encoder software `mpeg4`, ammesso solo nei test.
#![cfg(any(windows, target_os = "linux"))]

use std::path::PathBuf;
use std::ptr;
use std::sync::Arc;

use clipping_core::config::Container;
use clipping_core::playback::us_to_frame;
use clipping_core::ring::{Packet, PacketRing};
use clipping_media::{
    AacEncoder, ClipWriter, StreamInfo, VIDEO_STREAM, VideoParams, copy_clip, write_clip, write_mp4,
};
use ffmpeg_next as ffmpeg;
use ffmpeg_next::ffi as ff;

const FPS: i32 = 30;
const W: i32 = 320;
const H: i32 = 240;
const US: ff::AVRational = ff::AVRational {
    num: 1,
    den: 1_000_000,
};

/// Solo errori dal log di FFmpeg (niente statistiche dell'encoder nell'output dei test).
fn quiet_ffmpeg() {
    unsafe { ff::av_log_set_level(ff::AV_LOG_ERROR) };
}

fn temp_mp4(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("clipping-media-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let _ = std::fs::remove_file(&path);
    path
}

/// `secs` secondi di frame sintetici con `mpeg4`, GOP 30 a 30 fps.
fn mpeg4_video(secs: i32) -> (VideoParams, Vec<Packet>) {
    sw_video(c"mpeg4", secs)
}

/// Come [`mpeg4_video`] con l'encoder software `name` (es. `libaom-av1`).
fn sw_video(name: &std::ffi::CStr, secs: i32) -> (VideoParams, Vec<Packet>) {
    encode_video(name, secs, true)
}

/// Senza `scene_cuts` i keyframe di `mpeg4` sono solo quelli di inizio GOP,
/// non anche a ogni salto di luminosità.
fn encode_video(name: &std::ffi::CStr, secs: i32, scene_cuts: bool) -> (VideoParams, Vec<Packet>) {
    let mut out = Vec::new();
    unsafe {
        let codec = ff::avcodec_find_encoder_by_name(name.as_ptr());
        assert!(!codec.is_null(), "encoder {name:?} assente");
        let mut ctx = ff::avcodec_alloc_context3(codec);
        (*ctx).width = W;
        (*ctx).height = H;
        (*ctx).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV420P;
        (*ctx).time_base = ff::AVRational { num: 1, den: FPS };
        (*ctx).framerate = ff::AVRational { num: FPS, den: 1 };
        (*ctx).gop_size = FPS;
        (*ctx).max_b_frames = 0;
        (*ctx).bit_rate = 400_000;
        (*ctx).flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        // libaom: modalità veloce (le altre opzioni restano ignorate).
        let mut opts: *mut ff::AVDictionary = ptr::null_mut();
        ff::av_dict_set(&mut opts, c"usage".as_ptr(), c"realtime".as_ptr(), 0);
        ff::av_dict_set(&mut opts, c"cpu-used".as_ptr(), c"8".as_ptr(), 0);
        if !scene_cuts {
            ff::av_dict_set(
                &mut opts,
                c"sc_threshold".as_ptr(),
                c"1000000000".as_ptr(),
                0,
            );
        }
        // Kvazaar senza AVX2: la DLL Windows di FFmpeg usata in CI ci va in
        // crash (anche `ffmpeg.exe` da solo). L'app non usa Kvazaar.
        ff::av_dict_set(
            &mut opts,
            c"kvazaar-params".as_ptr(),
            c"cpuid=0".as_ptr(),
            0,
        );
        assert!(ff::avcodec_open2(ctx, codec, &mut opts) >= 0);
        ff::av_dict_free(&mut opts);
        let params = VideoParams {
            codec_id: (*codec).id,
            width: W as u32,
            height: H as u32,
            fps: FPS as u32,
            // Alcuni encoder (libaom su Linux) non danno header globale.
            extradata: if (*ctx).extradata.is_null() || (*ctx).extradata_size <= 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts((*ctx).extradata, (*ctx).extradata_size as usize)
                    .to_vec()
            },
        };

        let mut frame = ff::av_frame_alloc();
        (*frame).format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
        (*frame).width = W;
        (*frame).height = H;
        assert!(ff::av_frame_get_buffer(frame, 0) >= 0);
        let mut pkt = ff::av_packet_alloc();
        let drain = |ctx: *mut ff::AVCodecContext, out: &mut Vec<Packet>| loop {
            if ff::avcodec_receive_packet(ctx, pkt) < 0 {
                break;
            }
            let tb = (*ctx).time_base;
            out.push(Packet {
                stream: VIDEO_STREAM,
                pts: ff::av_rescale_q((*pkt).pts, tb, US),
                dts: ff::av_rescale_q((*pkt).dts, tb, US),
                duration: ff::av_rescale_q(1, tb, US),
                keyframe: (*pkt).flags & ff::AV_PKT_FLAG_KEY != 0,
                data: Arc::<[u8]>::from(std::slice::from_raw_parts(
                    (*pkt).data,
                    (*pkt).size as usize,
                ))
                .into(),
            });
            ff::av_packet_unref(pkt);
        };
        for i in 0..secs * FPS {
            assert!(ff::av_frame_make_writable(frame) >= 0);
            for plane in 0..3 {
                let h = if plane == 0 { H } else { H / 2 };
                let len = ((*frame).linesize[plane] * h) as usize;
                let value = if plane == 0 { (i * 7 % 256) as u8 } else { 128 };
                ptr::write_bytes((*frame).data[plane], value, len);
            }
            (*frame).pts = i64::from(i);
            assert!(ff::avcodec_send_frame(ctx, frame) >= 0);
            drain(ctx, &mut out);
        }
        assert!(ff::avcodec_send_frame(ctx, ptr::null()) >= 0);
        drain(ctx, &mut out);
        ff::av_packet_free(&mut pkt);
        ff::av_frame_free(&mut frame);
        ff::avcodec_free_context(&mut ctx);
        (params, out)
    }
}

/// `secs` secondi di sinusoide stereo a 48 kHz, a blocchi di 10 ms.
fn sine_audio(enc: &mut AacEncoder, secs: i64, freq: f32) -> Vec<Packet> {
    const BLOCK: usize = 480;
    let mut out = Vec::new();
    let mut n = 0usize;
    for block in 0..secs * 100 {
        let mut buf = Vec::with_capacity(BLOCK * 2);
        for _ in 0..BLOCK {
            let s = (2.0 * std::f32::consts::PI * freq * n as f32 / 48_000.0).sin() * 0.5;
            buf.extend_from_slice(&[s, s]);
            n += 1;
        }
        out.extend(enc.encode(&buf, block * 10_000).unwrap());
    }
    out
}

/// Mette i pacchetti nel ring in ordine di dts e prende gli ultimi 2 s.
fn ring_snapshot(mut packets: Vec<Packet>) -> Vec<Packet> {
    packets.sort_by_key(|p| p.dts);
    let mut ring = PacketRing::new(VIDEO_STREAM, 10_000_000);
    for p in packets {
        ring.push(p);
    }
    ring.snapshot(2_000_000)
}

#[test]
fn mux_roundtrip() {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    let mut aac = AacEncoder::new(1).unwrap();
    packets.extend(sine_audio(&mut aac, 3, 440.0));
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let snapshot = ring_snapshot(packets);
    let path = temp_mp4("roundtrip.mp4");
    write_mp4(&path, &info, &snapshot).unwrap();

    let mut input = ffmpeg::format::input(&path).unwrap();
    assert_eq!(input.nb_streams(), 2);
    let duration = input.duration();
    assert!(
        (1_900_000..=3_100_000).contains(&duration),
        "durata {duration} µs"
    );
    let first_video = input
        .packets()
        .find(|(s, _)| s.index() == VIDEO_STREAM)
        .map(|(_, p)| p)
        .expect("nessun pacchetto video");
    assert!(
        first_video.is_key(),
        "il primo pacchetto video non è keyframe"
    );
    assert_eq!(first_video.pts(), Some(0));
}

#[test]
fn mux_audio_preroll_starts_at_zero() {
    use clipping_media::{AudioPick, Reader, Sample};
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    let mut aac = AacEncoder::new(1).unwrap();
    packets.extend(sine_audio(&mut aac, 3, 440.0));
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let snapshot = ring_snapshot(packets);
    let first_video = snapshot
        .iter()
        .find(|p| p.stream == VIDEO_STREAM)
        .unwrap()
        .pts;
    assert!(
        snapshot
            .iter()
            .any(|p| p.stream == 1 && p.pts < first_video),
        "il ring deve dare audio di preroll"
    );
    let path = temp_mp4("preroll.mp4");
    write_mp4(&path, &info, &snapshot).unwrap();
    // L'audio prima del video si salta: il primo campione è allo zero.
    let mut r = Reader::open_with(&path, None, false, AudioPick::All).unwrap();
    let Some(Sample::Audio { pts_us, .. }) = r.read().unwrap() else {
        panic!("niente audio")
    };
    assert!(
        (-2_000..=2_000).contains(&pts_us),
        "primo audio a {pts_us} µs"
    );
}

#[test]
fn mux_start_inside_gop_cuts_exactly() {
    use clipping_media::{AudioPick, Reader, Sample};
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    packets.sort_by_key(|p| p.dts);
    let info = StreamInfo {
        video,
        audio: Vec::new(),
    };
    let end = packets.iter().map(|p| p.pts + p.duration).max().unwrap();
    // A metà GOP: il keyframe è a 1 s, la clip deve partire da 1,5 s.
    let start = 1_500_000;
    let path = temp_mp4("start_gop.mp4");
    write_clip(&path, Container::Mp4, &info, &packets, Some(start)).unwrap();
    let input = ffmpeg::format::input(&path).unwrap();
    let want = end - start;
    let duration = input.duration();
    assert!(
        (duration - want).abs() <= 40_000,
        "durata {duration} µs, attesa {want}"
    );
    // Il primo frame mostrato è allo zero, non mezzo secondo prima.
    let mut r = Reader::open_with(&path, None, true, AudioPick::All).unwrap();
    let Some(Sample::Video { pts_us, .. }) = r.read().unwrap() else {
        panic!("niente video")
    };
    assert!(
        (-2_000..=40_000).contains(&pts_us),
        "primo frame a {pts_us} µs"
    );
}

#[test]
fn mux_three_audio_tracks() {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    let mut audio = Vec::new();
    for (stream, freq) in [(1, 440.0), (2, 660.0), (3, 880.0)] {
        let mut aac = AacEncoder::new(stream).unwrap();
        packets.extend(sine_audio(&mut aac, 3, freq));
        audio.push(aac.params());
    }
    let info = StreamInfo { video, audio };
    let snapshot = ring_snapshot(packets);
    let path = temp_mp4("three_audio.mp4");
    write_mp4(&path, &info, &snapshot).unwrap();

    let input = ffmpeg::format::input(&path).unwrap();
    assert_eq!(input.nb_streams(), 4);
    let audio_defaults: Vec<bool> = input
        .streams()
        .filter(|s| s.parameters().medium() == ffmpeg::media::Type::Audio)
        .map(|s| {
            s.disposition()
                .contains(ffmpeg::format::stream::Disposition::DEFAULT)
        })
        .collect();
    assert_eq!(audio_defaults, vec![true, false, false]);
}

#[test]
fn aac_follows_time_jump() {
    quiet_ffmpeg();
    let mut aac = AacEncoder::new(1).unwrap();
    let block = vec![0.1f32; 1024 * 2];
    let mut before = Vec::new();
    for k in 0..50i64 {
        before.extend(aac.encode(&block, k * 1024 * 1_000_000 / 48_000).unwrap());
    }
    // Ripresa dalla sospensione: il motore riparte un'ora dopo.
    let wake = 3_600_000_000i64;
    let mut after = Vec::new();
    for k in 0..50i64 {
        after.extend(
            aac.encode(&block, wake + k * 1024 * 1_000_000 / 48_000)
                .unwrap(),
        );
    }
    assert!(before.iter().all(|p| p.pts < 2_000_000), "prima del salto");
    // A parte il pacchetto ancora in coda nell'encoder, tutto segue il nuovo istante.
    let late: Vec<i64> = after
        .iter()
        .map(|p| p.pts)
        .filter(|t| *t < wake - 100_000)
        .collect();
    assert!(
        late.len() <= 2,
        "pacchetti rimasti all'ora vecchia: {late:?}"
    );
    let last = after.last().unwrap().pts;
    assert!(
        (wake..wake + 1_100_000).contains(&last),
        "ultimo pts {last}"
    );
}

/// Due frame a 1 µs di distanza cadono sullo stesso tick a 90 kHz: il mux
/// deve comunque scrivere dts crescenti invece di fallire con EINVAL.
#[test]
fn mux_accepts_timestamps_on_same_tick() {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(1);
    let t = packets[4].dts + 1;
    packets[5].dts = t;
    packets[5].pts = t;
    let info = StreamInfo {
        video,
        audio: vec![],
    };
    let path = temp_mp4("same-tick.mp4");
    write_mp4(&path, &info, &packets).unwrap();
    let mut input = ffmpeg::format::input(&path).unwrap();
    let dts: Vec<i64> = input.packets().filter_map(|(_, p)| p.dts()).collect();
    assert!(
        dts.windows(2).all(|w| w[0] < w[1]),
        "dts non crescenti: {dts:?}"
    );
}

/// Clip di prova da ~2 s (video mpeg4 + 1 traccia AAC) per probe e miniatura.
#[test]
fn writer_streams_without_keeping_packets() {
    use clipping_media::Reader;
    quiet_ffmpeg();
    let (video, packets) = mpeg4_video(10);
    let mut aac = AacEncoder::new(1).unwrap();
    let audio = sine_audio(&mut aac, 10, 440.0);
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let path = temp_mp4("writer.mp4");
    let mut all: Vec<Packet> = packets.into_iter().chain(audio).collect();
    all.sort_by_key(|p| p.dts);
    let mut w = ClipWriter::create(&path, Container::Mp4, &info).unwrap();
    for p in &all {
        w.write(p).unwrap();
    }
    w.finish().unwrap();
    let r = Reader::open(&path, None).unwrap();
    assert_eq!(r.audio_streams, 1);
    assert!(
        (9_800_000..=10_200_000).contains(&r.duration_us),
        "durata {} µs",
        r.duration_us
    );
}

/// Ogni codec in ogni formato: metadati, miniatura e tutti i frame.
#[test]
fn every_codec_fits_every_container() {
    use clipping_media::{Reader, Sample};
    quiet_ffmpeg();
    for (enc, codec) in [
        (c"libopenh264", "h264"),
        (c"libkvazaar", "hevc"),
        (c"libaom-av1", "av1"),
    ] {
        let (video, mut packets) = sw_video(enc, 2);
        let mut aac = AacEncoder::new(1).unwrap();
        packets.extend(sine_audio(&mut aac, 2, 440.0));
        packets.sort_by_key(|p| p.dts);
        let info = StreamInfo {
            video,
            audio: vec![aac.params()],
        };
        for c in Container::ALL {
            // AV1 in MOV non è previsto (vedi `Container::holds`).
            if codec == "av1" && c == Container::Mov {
                continue;
            }
            let what = format!("{codec} in {}", c.label());
            let path = temp_mp4(&format!("all-{codec}.{}", c.ext()));
            write_clip(&path, c, &info, &packets, None).expect(&what);
            let m = clipping_media::probe(&path).unwrap();
            assert_eq!((m.codec.as_str(), m.audio_tracks), (codec, 1), "{what}");
            assert_eq!(m.fps, FPS as u32, "{what}");
            let thumb = temp_mp4("all.jpg");
            clipping_media::thumbnail(&path, &thumb, 160).expect(&what);
            let mut r = Reader::open(&path, None).unwrap();
            let (mut frames, mut next) = (0, None);
            while let Some(s) = r.read().unwrap() {
                match s {
                    Sample::Video { .. } => frames += 1,
                    // Un frame attaccato all'altro: niente gracchi.
                    Sample::Audio { pts_us, pcm, .. } => {
                        let at = us_to_frame(pts_us + 1_000_000);
                        assert!(next.is_none_or(|n| n == at), "{what}: {next:?} {at}");
                        next = Some(at + pcm.len() as u64 / 2);
                    }
                }
            }
            assert_eq!(frames, 2 * FPS, "{what}");
        }
    }
}

/// L'MKV non sa saltare i frame prima dell'inizio: la clip parte dal keyframe,
/// ma resta intera e in ordine.
#[test]
fn mkv_starts_from_the_keyframe() {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    packets.sort_by_key(|p| p.dts);
    let info = StreamInfo {
        video,
        audio: Vec::new(),
    };
    let path = temp_mp4("start_gop.mkv");
    write_clip(&path, Container::Mkv, &info, &packets, Some(1_500_000)).unwrap();
    let m = clipping_media::probe(&path).unwrap();
    assert!(
        (2_900..=3_100).contains(&m.duration_ms),
        "{}",
        m.duration_ms
    );
}

#[test]
fn aac_flush_returns_last_block() {
    quiet_ffmpeg();
    let mut aac = AacEncoder::new(1).unwrap();
    // Meno di un blocco (1024): niente pacchetti finché non si chiude.
    let out = aac.encode(&vec![0.1; 1000 * 2], 0).unwrap();
    assert!(out.is_empty());
    let out = aac.flush().unwrap();
    assert!(!out.is_empty(), "flush senza pacchetti");
}

#[test]
fn writer_dropped_removes_file() {
    quiet_ffmpeg();
    let (video, packets) = mpeg4_video(1);
    let info = StreamInfo {
        video,
        audio: Vec::new(),
    };
    let path = temp_mp4("writer-drop.mp4");
    let mut w = ClipWriter::create(&path, Container::Mp4, &info).unwrap();
    for p in packets.iter().take(10) {
        w.write(p).unwrap();
    }
    assert!(path.exists());
    drop(w);
    assert!(!path.exists(), "file parziale rimasto");
}

fn sample_clip(name: &str) -> PathBuf {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    let mut aac = AacEncoder::new(1).unwrap();
    packets.extend(sine_audio(&mut aac, 3, 440.0));
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let path = temp_mp4(name);
    write_mp4(&path, &info, &ring_snapshot(packets)).unwrap();
    path
}

#[test]
fn probe_reads_duration_and_streams() {
    let path = sample_clip("probe.mp4");
    let m = clipping_media::probe(&path).unwrap();
    assert!(
        (1_900..=2_100).contains(&m.duration_ms),
        "durata {}",
        m.duration_ms
    );
    assert_eq!(m.audio_tracks, 1);
    assert_eq!((m.width, m.height), (W as u32, H as u32));
    assert_eq!(m.fps, FPS as u32);
    assert!(!m.codec.is_empty());
    assert!(m.bitrate_kbps > 0);
    assert_eq!(m.size_bytes, std::fs::metadata(&path).unwrap().len());
}

#[test]
fn thumbnail_writes_jpeg() {
    let path = sample_clip("thumb.mp4");
    let out = temp_mp4("thumb.jpg");
    clipping_media::thumbnail(&path, &out, 160).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
    // I frame sintetici sono quasi uniformi: il JPEG è piccolo ma completo.
    assert!(bytes.len() > 100, "jpeg di {} byte", bytes.len());
    assert_eq!(&bytes[bytes.len() - 2..], &[0xFF, 0xD9]);
    assert!(!out.with_extension("jpg.tmp").exists());
}

#[test]
fn probe_empty_file_errors() {
    let path = temp_mp4("vuoto.mp4");
    std::fs::write(&path, b"").unwrap();
    assert!(clipping_media::probe(&path).is_err());
    std::fs::write(&path, b"non sono un mp4").unwrap();
    assert!(clipping_media::probe(&path).is_err());
}

/// Clip di prova da 3 s con due tracce audio (Gioco e Mic separati).
fn two_track_clip(name: &str) -> PathBuf {
    quiet_ffmpeg();
    let (video, mut packets) = mpeg4_video(3);
    let mut audio = Vec::new();
    for (stream, freq) in [(1, 440.0), (2, 660.0)] {
        let mut aac = AacEncoder::new(stream).unwrap();
        packets.extend(sine_audio(&mut aac, 3, freq));
        audio.push(aac.params());
    }
    let path = temp_mp4(name);
    packets.sort_by_key(|p| p.dts);
    write_mp4(&path, &StreamInfo { video, audio }, &packets).unwrap();
    path
}

#[test]
fn reader_reads_video_and_two_audio_tracks() {
    use clipping_media::{Reader, Sample};
    let path = two_track_clip("reader.mp4");
    let mut r = Reader::open(&path, None).unwrap();
    assert_eq!((r.width, r.height, r.fps), (W as u32, H as u32, FPS as u32));
    assert_eq!(r.audio_streams, 2);
    assert!(
        (2_900_000..=3_100_000).contains(&r.duration_us),
        "{}",
        r.duration_us
    );
    let (mut frames, mut last, mut audio) = (0, -1, [0usize; 2]);
    while let Some(s) = r.read().unwrap() {
        match s {
            Sample::Video { pts_us, bgra } => {
                assert_eq!(bgra.len(), (W * H * 4) as usize);
                assert_eq!(bgra[3], 255);
                assert!(pts_us > last, "pts non crescenti");
                last = pts_us;
                frames += 1;
            }
            Sample::Audio { stream, pcm, .. } => {
                assert_eq!(pcm.len() % 2, 0);
                audio[stream] += pcm.len() / 2;
            }
        }
    }
    assert!(frames >= 85, "solo {frames} frame");
    for n in audio {
        assert!(n >= 130_000, "audio corto: {n} campioni");
    }
}

#[test]
fn reader_scales_and_seeks() {
    use clipping_media::{Reader, Sample};
    let path = two_track_clip("reader_seek.mp4");
    let mut r = Reader::open(&path, Some(160)).unwrap();
    assert_eq!((r.width, r.height), (160, 120));
    r.set_audio(false);
    r.seek(1_500_000).unwrap();
    let first = match r.read().unwrap().expect("niente dopo il seek") {
        Sample::Video { pts_us, bgra } => {
            assert_eq!(bgra.len(), 160 * 120 * 4);
            pts_us
        }
        Sample::Audio { .. } => panic!("audio spento ma ricevuto"),
    };
    assert!(
        (1_466_000..1_600_000).contains(&first),
        "primo frame a {first}"
    );
    // Seek indietro dopo aver letto: si riparte dal punto giusto.
    r.seek(200_000).unwrap();
    let Some(Sample::Video { pts_us, .. }) = r.read().unwrap() else {
        panic!("niente video")
    };
    assert!(
        (166_000..300_000).contains(&pts_us),
        "dopo seek indietro: {pts_us}"
    );
}

#[test]
fn reader_opens_one_audio_track_without_video() {
    use clipping_media::{AudioPick, Reader, Sample};
    let path = two_track_clip("reader_audio.mp4");
    let mut r = Reader::open_with(&path, None, false, AudioPick::Only(1)).unwrap();
    assert_eq!(r.audio_streams, 2, "conta tutte le tracce del file");
    let mut n = 0usize;
    while let Some(s) = r.read().unwrap() {
        match s {
            Sample::Audio { stream, pcm, .. } => {
                assert_eq!(stream, 1, "solo la traccia chiesta");
                n += pcm.len() / 2;
            }
            Sample::Video { .. } => panic!("video spento ma ricevuto"),
        }
    }
    assert!(n >= 130_000, "audio corto: {n}");
    // Traccia che non esiste: errore chiaro.
    assert!(Reader::open_with(&path, None, false, AudioPick::Only(5)).is_err());
}

#[test]
fn reader_opens_audio_only_wav() {
    use clipping_media::{AudioPick, Reader, Sample};
    // WAV PCM 16 bit stereo 48 kHz, 2 s di silenzio.
    let (rate, ch, secs) = (48_000u32, 2u16, 2u32);
    let data = rate * ch as u32 * 2 * secs;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(ch.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * ch as u32 * 2).to_le_bytes());
    wav.extend((ch * 2).to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data.to_le_bytes());
    wav.resize(wav.len() + data as usize, 0);
    let path = temp_mp4("voce.wav");
    std::fs::write(&path, &wav).unwrap();
    // probe vuole un video; il reader no.
    assert!(clipping_media::probe(&path).is_err());
    let mut r = Reader::open_with(&path, None, false, AudioPick::Only(0)).unwrap();
    assert!(
        (1_950_000..=2_050_000).contains(&r.duration_us),
        "{}",
        r.duration_us
    );
    assert!(matches!(
        r.read().unwrap(),
        Some(Sample::Audio { stream: 0, .. })
    ));
}

/// AV1 senza header globale (come Quick Sync): l'`av1C` viene dal primo
/// pacchetto; poi il file si legge (dav1d o decoder GPU) come gli altri.
#[test]
fn av1_without_extradata_muxes_and_decodes() {
    use clipping_media::{Reader, Sample};
    quiet_ffmpeg();
    let (mut video, packets) = sw_video(c"libaom-av1", 2);
    assert_eq!(video.codec_id, ff::AVCodecID::AV_CODEC_ID_AV1);
    video.extradata.clear();
    let info = StreamInfo {
        video,
        audio: Vec::new(),
    };
    let path = temp_mp4("av1.mp4");
    write_mp4(&path, &info, &packets).unwrap();
    let m = clipping_media::probe(&path).unwrap();
    assert_eq!(m.codec, "av1");
    assert_eq!((m.width, m.height), (W as u32, H as u32));
    let thumb = temp_mp4("av1.jpg");
    clipping_media::thumbnail(&path, &thumb, 160).unwrap();
    assert_eq!(&std::fs::read(&thumb).unwrap()[..2], &[0xFF, 0xD8]);
    let mut r = Reader::open(&path, None).unwrap();
    let mut frames = 0;
    while let Some(s) = r.read().unwrap() {
        if let Sample::Video { bgra, .. } = s {
            assert_eq!(bgra.len(), (W * H * 4) as usize);
            frames += 1;
        }
    }
    assert_eq!(frames, 2 * FPS);
}

/// Presi in coda e raccolti dopo, i frame sono gli stessi della lettura
/// normale e nello stesso ordine.
#[test]
fn grabbed_frames_match_the_read_ones() {
    use clipping_media::{AudioPick, Reader, Sample};
    let path = two_track_clip("reader_grab.mp4");
    let open = || Reader::open_with(&path, Some(160), true, AudioPick::None).unwrap();
    let mut all = Vec::new();
    let mut r = open();
    while let Some(s) = r.read().unwrap() {
        if let Sample::Video { pts_us, bgra } = s {
            all.push((pts_us, bgra));
        }
    }
    let every4: Vec<_> = all.iter().step_by(4).cloned().collect();
    let mut r = open();
    let mut got = Vec::new();
    for (n, (pts, _)) in every4.iter().enumerate() {
        assert!(r.grab(*pts).unwrap(), "niente a {pts}");
        // Due in corso, poi si raccoglie il più vecchio.
        if n > 0 {
            got.push(r.collect().unwrap());
        }
    }
    got.push(r.collect().unwrap());
    assert!(got == every4, "frame diversi");
    assert!(!r.grab(60_000_000).unwrap(), "oltre la fine non c'è niente");
    assert!(r.collect().is_none());
    // Un salto butta quelli in coda.
    r.seek(0).unwrap();
    r.grab(0).unwrap();
    r.seek(1_000_000).unwrap();
    assert!(r.collect().is_none());
    assert!(r.grab(1_000_000).unwrap());
}

/// Pacchetti di `path`: (stream, pts µs, dts µs, keyframe), e tag del video.
fn packets_of(path: &std::path::Path) -> (Vec<(usize, i64, i64, bool)>, u32) {
    let mut input = ffmpeg::format::input(path).unwrap();
    let tag = unsafe { (*input.stream(0).unwrap().parameters().as_ptr()).codec_tag };
    let v = input
        .packets()
        .map(|(s, p)| {
            let us =
                |t: Option<i64>| unsafe { ff::av_rescale_q(t.unwrap(), s.time_base().into(), US) };
            (s.index(), us(p.pts()), us(p.dts()), p.is_key())
        })
        .collect();
    (v, tag)
}

fn no_cancel() -> std::sync::atomic::AtomicBool {
    std::sync::atomic::AtomicBool::new(false)
}

/// Il taglio inizia nel punto scelto, a metà GOP: il keyframe prima c'è ma
/// con tempi negativi, e la clip dura quanto chiesto con tutte le tracce.
#[test]
fn trim_starts_inside_the_gop() {
    quiet_ffmpeg();
    let (video, mut packets) = encode_video(c"mpeg4", 3, false);
    let keys: Vec<i64> = packets
        .iter()
        .filter(|p| p.keyframe)
        .map(|p| p.pts)
        .collect();
    let key = *keys.iter().rfind(|&&k| k < 1_490_000).unwrap();
    let info = StreamInfo {
        audio: (0..2)
            .map(|_| AacEncoder::new(1).unwrap().params())
            .collect(),
        video,
    };
    for stream in 1..=2 {
        let mut aac = AacEncoder::new(stream).unwrap();
        packets.extend(sine_audio(&mut aac, 3, 440.0));
    }
    packets.sort_by_key(|p| p.dts);
    let src = temp_mp4("trim-src.mp4");
    write_mp4(&src, &info, &packets).unwrap();
    for to in [Container::Mp4, Container::Mov] {
        let dst = temp_mp4(&format!("trim-dst.{}", to.ext()));
        copy_clip(&src, &dst, to, Some((1_500_000, 2_500_000)), &no_cancel()).unwrap();
        let m = clipping_media::probe(&dst).unwrap();
        assert!((980..=1_050).contains(&m.duration_ms), "{}", m.duration_ms);
        assert_eq!(m.audio_tracks, 2);
        let (p, _) = packets_of(&dst);
        let video: Vec<_> = p.iter().filter(|p| p.0 == 0).collect();
        assert!(video[0].3, "non parte da un keyframe");
        let want = key - 1_500_000;
        assert!((video[0].1 - want).abs() < 1_000, "{} {keys:?}", video[0].1);
        assert!(video.last().unwrap().1 < 1_000_000);
        // L'anteprima parte dal punto scelto.
        let mut r = clipping_media::Reader::open(&dst, None).unwrap();
        r.set_audio(false);
        let Some(clipping_media::Sample::Video { pts_us, .. }) = r.read().unwrap() else {
            panic!("niente video")
        };
        assert!((0..40_000).contains(&pts_us), "primo frame a {pts_us}");
    }
}

#[test]
fn trim_cancelled_or_empty_leaves_no_file() {
    let src = two_track_clip("trim-cancel-src.mp4");
    let dst = temp_mp4("trim-cancel.mp4");
    let stop = std::sync::atomic::AtomicBool::new(true);
    let e = copy_clip(&src, &dst, Container::Mp4, Some((0, 1_000_000)), &stop).unwrap_err();
    assert_eq!(format!("{e:#}"), clipping_media::CANCELLED);
    assert!(!dst.exists());
    assert!(copy_clip(&src, &dst, Container::Mp4, Some((500_000, 0)), &no_cancel()).is_err());
    assert!(!dst.exists());
}

/// MKV → MP4 (copia per Fireshare): tutto il video, HEVC col tipo `hvc1`.
#[test]
fn mkv_becomes_mp4() {
    quiet_ffmpeg();
    let (video, mut packets) = sw_video(c"libkvazaar", 2);
    let mut aac = AacEncoder::new(1).unwrap();
    packets.extend(sine_audio(&mut aac, 2, 440.0));
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let src = temp_mp4("remux-src.mkv");
    write_clip(&src, Container::Mkv, &info, &ring_snapshot(packets), None).unwrap();
    let dst = temp_mp4("remux-dst.mp4");
    copy_clip(&src, &dst, Container::Mp4, None, &no_cancel()).unwrap();
    let (p, tag) = packets_of(&dst);
    assert_eq!(p.iter().filter(|p| p.0 == 0).count(), 2 * FPS as usize);
    assert_eq!(tag, u32::from_le_bytes(*b"hvc1"));
    let m = clipping_media::probe(&dst).unwrap();
    assert!(
        (1_950..=2_100).contains(&m.duration_ms),
        "{}",
        m.duration_ms
    );
    assert_eq!(m.audio_tracks, 1);
}
