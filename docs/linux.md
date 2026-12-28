# Clipping su Linux

Due modi:

- **AppImage**: un file solo, `Clipping-x86_64.AppImage`, qualsiasi distro. Si aggiorna da sola.
- **Arch / CachyOS / Manjaro**: pacchetto dal repo pacman di Clipping. Niente runtime AppImage (~18 MB di RAM in meno); gli aggiornamenti arrivano con `pacman -Syu`.

## Cosa serve

- Desktop Wayland con xdg-desktop-portal (KDE Plasma, GNOME, niri, Hyprland). X11 funziona come ripiego.
- PipeWire (audio e cattura schermo).
- Distro recente (glibc 2.39 o più: Arch, Fedora 40+, Ubuntu 24.04+, Debian 13).
- Scheda video:
  - AMD / Intel: driver Mesa con VA-API (Arch: `mesa`, che include VA-API; Debian/Ubuntu: `mesa-va-drivers`).
  - NVIDIA: driver proprietario (NVENC).
- Per il token di Fireshare: un portachiavi (KWallet, GNOME Keyring o KeePassXC con Secret Service). Senza, il token va in un file cifrato con `systemd-creds` (systemd 256 o più).

## Arch (pacman)

In `/etc/pacman.conf`, in fondo, **uno** dei due:

```ini
# stabile
[clipping]
SigLevel = Required
Server = https://github.com/CrashWho/Clipping-App/releases/download/arch

# build di prova (Beta)
[clipping-beta]
SigLevel = Required
Server = https://github.com/CrashWho/Clipping-App/releases/download/arch-beta
```

Poi `sudo pacman -Syu clipping`. Il binario è in `/usr/lib/clipping` (con FFmpeg), il comando `clipping` in `/usr/bin`. Disinstallare: `sudo pacman -R clipping` (impostazioni e clip restano).

Con il pacchetto l'app non si aggiorna da sola: lo fa pacman. Le build arrivano nel repo come le AppImage: Beta subito, stabile quando la promuovi.

Firma: pacchetti e database sono firmati con GPG (segreto `ARCH_GPG_KEY` nel repo GitHub). Una volta sola, prima del primo `pacman -Syu`, si fida della chiave:

```sh
curl -O https://github.com/CrashWho/Clipping-App/releases/download/arch/clipping.asc
sudo pacman-key --add clipping.asc
sudo pacman-key --lsign-key <IMPRONTA>
```

Creare la chiave (una volta, sul PC): `gpg --batch --passphrase '' --quick-gen-key "Clipping repo" ed25519 sign never`. Privata → segreto `ARCH_GPG_KEY`: `gpg --armor --export-secret-keys <IMPRONTA>`. La pubblica la carica la CI (`arch/clipping.asc`).

## Avvio

```sh
chmod +x Clipping-x86_64.AppImage
./Clipping-x86_64.AppImage
```

Al primo avvio il desktop chiede cosa condividere: scegli lo **schermo** del gioco (o su niri la voce **niri Dynamic Cast Target**, così Clipping registra solo la finestra del gioco). La scelta resta ricordata. Per cambiarla: menu della tray → "Cambia schermo o finestra…" oppure `clipping --pick-screen`.

Se l'AppImage non parte per FUSE: `./Clipping-x86_64.AppImage --appimage-extract-and-run`.

## Comandi

| Comando | Cosa fa |
|---|---|
| `clipping` | apre Clipping o la sua finestra |
| `clipping --tray` | avvia senza finestra |
| `clipping --save` | salva la clip |
| `clipping --pause` | pausa / riprendi il buffer |
| `clipping --pick-screen` | richiede schermo o finestra da registrare |
| `clipping --quit` | chiude Clipping |

(`clipping` = il percorso dell'AppImage.)

## Tasto F8

- **KDE, GNOME 48+, Hyprland**: Clipping chiede F8 al desktop (portale GlobalShortcuts). Il tasto si cambia anche dalle impostazioni del desktop.
- **niri dopo la 26.04** (protocollo `xx-hotkey-v1`): niente da configurare, il tasto si sceglie in Impostazioni → Tasto e notifiche. Se nel config di niri c'è ancora il bind di F8 vince quello: toglilo e riavvia Clipping.
- **niri fino alla 26.04, Sway**: lega F8 al comando nel config, es. niri (`~/.config/niri/config.kdl`):

```kdl
binds {
    F8 { spawn "/home/TUO_UTENTE/Applications/Clipping-x86_64.AppImage" "--save"; }
}

spawn-at-startup "/home/TUO_UTENTE/Applications/Clipping-x86_64.AppImage" "--tray"
```

## Tema matugen

Impostazioni → App → Tema → **Matugen**: Clipping scrive il template
`~/.config/clipping/matugen-template.json`. In `~/.config/matugen/config.toml`:

```toml
[templates.clipping]
input_path = '~/.config/clipping/matugen-template.json'
output_path = '~/.config/clipping/matugen.json'
```

A ogni cambio sfondo matugen riscrive i colori, la finestra li prende in 2 s.
Con DankMaterialShell non serve altro: senza `matugen.json` Clipping legge
`~/.cache/dms/dms-colors.json` (chiaro/scuro come DMS).

## Differenze da Windows

- **Giochi**: su niri Clipping legge la finestra a fuoco (registra a schermo pieno o i giochi noti, come su Windows). Su altri desktop Wayland non si può sapere la finestra a fuoco: registra mentre è aperto un gioco riconosciuto (Steam/Proton, elenco Discord, giochi aggiunti a mano).
- **Tray**: KDE sì; GNOME serve l'estensione AppIndicator; niri/Sway con waybar (modulo `tray`). Senza tray tutto funziona: si apre rilanciando `clipping`.
- **Avviso dopo F8**: notifica del desktop (su niri serve un demone, es. mako).
- **Finestra**: chiudendola il processo dell'interfaccia esce e la RAM torna al sistema; il buffer resta attivo.
- **Anti-cheat**: Rainbow Six Siege (BattlEye) non gira su Linux.

## File

- Config: `~/.config/clipping/config.toml`
- Libreria e scelta dello schermo: `~/.local/share/clipping/`
- Log, miniature: `~/.local/state/clipping/clipping.log`
- Clip: `~/Videos/Clipping` (o la cartella scelta)
