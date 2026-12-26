# Clipping

Registra gli ultimi momenti di gioco e li salva con un tasto (F8). Libreria,
editor e caricamento su Fireshare nella stessa app. Tutto locale, niente account.

- Windows 10/11 e Linux (Wayland, PipeWire); encoder della scheda video
  (AMD, NVIDIA, Intel), OpenH264 come ripiego.
- Rust + GPUI (`=0.2.2`) e FFmpeg.

## Struttura

| Cartella | Contenuto |
| --- | --- |
| `app` | programma: motore, tray, finestra, editor |
| `crates/clipping-core` | logica senza sistema: buffer, progetti, indice, config |
| `crates/clipping-capture` | cattura (WGC/DXGI, portale + PipeWire) |
| `crates/clipping-audio` | audio (WASAPI, PipeWire) |
| `crates/clipping-media` | encoder, lettura e scrittura video |
| `crates/clipping-gfx` | compositor dell'editor |
| `crates/clipping-share` | Fireshare ed elenco dei giochi |
| `installer`, `packaging` | installer Windows, AppImage e pacchetto Arch |

## Compilare

Serve FFmpeg 8.1 condiviso (build LGPL di BtbN) con `FFMPEG_DIR` impostata.
I pacchetti di sistema e i passi esatti sono in `.github/workflows/ci.yml`.

```sh
cargo test --workspace
cargo build --release -p clipping
```

## Guide

- [Linux](docs/linux.md)
- [Aggiornamenti e firma](docs/aggiornamenti.md)

## Licenza

Codice visibile, non open source: tutti i diritti riservati. Font, `third_party`
e `app/protocols` hanno le loro licenze, indicate nei file.
