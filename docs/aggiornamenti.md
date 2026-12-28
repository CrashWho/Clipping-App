# Aggiornamenti dal server

## Come funziona

1. La CI compila su Windows.
2. Il job `publish` (Linux, separato dalla build) crea `latest.json`
   (`build`, nome zip, SHA-256) e lo firma con Ed25519. I file grossi vanno
   nella Release `build-<n>` di questo repo; sul server, via SFTP, solo
   manifest e firma, dopo aver controllato che lo zip arrivi davvero.
3. L'app scarica `latest.json` + `latest.json.sig`, verifica la firma con la
   chiave pubblica compilata dentro, poi chiede lo zip al server, che
   rinvia a GitHub, e ne controlla lo SHA-256. Firma
   sbagliata = aggiornamento rifiutato. Chi ruba l'accesso al server o le
   credenziali di caricamento non può spingere build: serve la chiave privata,
   che esiste solo nei segreti GitHub.

Sul server, nella cartella servita:

```
latest.json              latest.json.sig              (stabile)
latest-beta.json         latest-beta.json.sig         (Beta)
latest-linux.json        latest-linux.json.sig
latest-linux-beta.json   latest-linux-beta.json.sig
arch/  arch-beta/        (repo pacman, solo con ARCH_GPG_KEY)
```

## Rinvio a GitHub (nginx)

Le app chiedono tutto a `UPDATE_URL`: chi non trova un file sul server va
mandato alla Release. Nel blocco `server` di `update.vanillacraft.it`, `location /`
diventa così (se ce n'è già una, va sostituita) e si aggiunge `@github`:

```nginx
    location / {
        autoindex off;
        add_header Cache-Control "no-cache" always;
        try_files $uri @github;
    }
    location @github {
        rewrite "^/((?:clipping-(?:win64|linux64)|Clipping(?:-Setup)?)-([0-9]+)[A-Za-z0-9._-]*)$" https://github.com/CrashWho/Clipping-App/releases/download/build-$2/$1 redirect;
        rewrite "^/(Clipping-Setup\.exe|Clipping-x86_64\.AppImage)$" https://github.com/CrashWho/Clipping-App/releases/latest/download/$1 redirect;
        return 404;
    }
```

Poi `nginx -t && systemctl reload nginx`. I file presenti sul server vincono
sul rinvio. Senza questa parte la CI si ferma prima di pubblicare il manifest.

## Impostazioni GitHub (Settings → Secrets and variables → Actions)

| Nome | Tipo | Valore |
|---|---|---|
| `UPDATE_SIGNING_KEY` | segreto | contenuto di `clipping-update.pem` |
| `UPDATE_PUBLIC_KEY` | variabile | 64 caratteri hex (vedi sotto) |
| `UPDATE_NEXT_PUBLIC_KEY` | variabile | di solito vuota: chiave pubblica nuova durante un cambio di chiave |
| `UPDATE_URL` | variabile | `https://update.vanillacraft.it/` |
| `UPDATE_SSH_HOST` | segreto | host SSH del server |
| `UPDATE_SSH_PORT` | segreto | porta SSH (vuoto = 22) |
| `UPDATE_SSH_USER` | segreto | utente di caricamento |
| `UPDATE_SSH_DIR` | segreto | cartella sul server |
| `UPDATE_SSH_KEY` | segreto | chiave privata SSH dell'utente di caricamento |
| `UPDATE_SSH_KNOWN_HOSTS` | segreto | output di `ssh-keyscan -p <porta> <host>` |
| `ARCH_GPG_KEY` | segreto | facoltativo: chiave GPG del repo pacman ([Linux](linux.md)); senza, il pacchetto Arch non si fa |
| `FFMPEG_SHA256`, `FFMPEG_LINUX_SHA256` | variabile | facoltative: hash atteso di FFmpeg |

Manca un valore → il passo relativo si salta, la build va avanti.

## Chiave di firma degli aggiornamenti

Da Git Bash (installato con Git per Windows), una volta sola:

```bash
openssl genpkey -algorithm ed25519 -out clipping-update.pem
openssl pkey -in clipping-update.pem -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n'
```

- Contenuto di `clipping-update.pem` → segreto `UPDATE_SIGNING_KEY`.
- Riga stampata (64 caratteri) → variabile `UPDATE_PUBLIC_KEY`.
- Tenere una copia del `.pem` offline (chiavetta/password manager), poi
  cancellarlo dal PC. Persa la chiave, le app installate non accettano più
  aggiornamenti: bisognerebbe reinstallarle a mano.

## Canali: Beta e stabile

- Ogni build verde va nel canale **Beta** (`latest-beta.json` + firma). La
  ricevono solo le app con "Build di prova (Beta)" attivo nelle impostazioni.
- Il canale **stabile** (`latest.json`), quello di tutti, cambia solo a mano:
  GitHub → Actions → **promuovi a stabile** → *Run workflow*. Copia l'ultima
  Beta nello stabile (circa 30 s, nessuna ricompilazione) e segna la sua
  Release come ultima (le Beta sono "pre-release"). Nel campo si può
  scrivere il numero di build atteso: se l'ultima Beta è un'altra, si ferma.
- Ogni build ha anche l'installer `Clipping-Setup-<build>.exe`. La promozione lo copia
  in `Clipping-Setup.exe` nella Release: `https://update.vanillacraft.it/Clipping-Setup.exe`
  è il link fisso da dare, sempre l'ultima stabile.
- Il repo è pubblico: chi lo trova può scaricare anche le Beta.
- Le Release vecchie restano. Non cancellare quelle della Beta e della stabile
  attuali: le app scaricano da lì.
- La CI parte solo a mano. Numero di build = numero della run + `BUILD_BASE`
  (in `ci.yml`): non abbassarlo, le app rifiutano numeri più bassi del loro.

## Beta senza compilare su GitHub

La build Windows si compila fuori (sessione Claude), GitHub firma e carica e
basta: circa 1 minuto Linux invece di 45 minuti di build.

1. Numero = ultima run del workflow `ci` + 1 + `BUILD_BASE`. Si compila con quello
   (`CLIPPING_BUILD`), con `CLIPPING_UPDATE_URL` e `CLIPPING_UPDATE_KEY`.
2. Zip `clipping-win64-<n>.zip` (file nella radice, massimo 100 MB) da solo
   in un ramo orfano `sessione-<n>`, mai unito. Pubblicata la Beta, il ramo si
   cancella.
3. Actions → **ci** → *Run workflow* → branch principale, campo `sessione` =
   `<n>`. Prima di firmare controlla file, URL, chiave pubblica e numero
   dentro l'exe; se qualcosa non torna si ferma e non pubblica.
4. Provata la Beta, si può promuovere come le altre.

Limiti: solo Windows e senza installer, quindi dopo la promozione
`Clipping-Setup.exe` resta quello di prima (chi lo usa si aggiorna da solo) e
la stabile Linux non cambia. Se intanto parte un'altra run, il numero è già
usato: va ricompilata col successivo.
