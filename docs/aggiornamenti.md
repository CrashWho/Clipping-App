# Aggiornamenti da GitHub

## Come funziona

1. La CI compila su Windows.
2. Il job `publish` (Linux, separato dalla build) crea `latest.json`
   (`build`, nome zip, SHA-256), lo firma con Ed25519 e carica tutto nella
   Release `aggiornamenti` di questo repo: prima lo zip, poi firma e manifest.
3. L'app scarica `latest.json` + `latest.json.sig`, verifica la firma con la
   chiave pubblica compilata dentro, poi lo zip col suo SHA-256. Firma
   sbagliata = aggiornamento rifiutato. Chi riesce a scrivere nella Release
   non può spingere build: serve la chiave privata,
   che esiste solo nei segreti GitHub.

La Release fa da cartella, `UPDATE_URL` punta lì:

```
latest.json, latest-linux.json              stabile (ognuno col suo .sig)
latest-beta.json, latest-linux-beta.json    Beta (idem)
clipping-win64-<n>.zip, Clipping-Setup-<n>.exe, file Linux   (ultimi 3 + stabile)
Clipping-Setup.exe, Clipping-x86_64.AppImage                 link fissi alla stabile
```

## Impostazioni GitHub (Settings → Secrets and variables → Actions)

| Nome | Tipo | Valore |
|---|---|---|
| `UPDATE_SIGNING_KEY` | segreto | contenuto di `clipping-update.pem` |
| `UPDATE_PUBLIC_KEY` | variabile | 64 caratteri hex (vedi sotto) |
| `UPDATE_NEXT_PUBLIC_KEY` | variabile | di solito vuota: chiave pubblica nuova durante un cambio di chiave |
| `UPDATE_URL` | variabile | `https://github.com/CrashWho/Clipping-App/releases/download/aggiornamenti/` |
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
  Beta nello stabile (circa 30 s, nessuna ricompilazione). Nel campo si può
  scrivere il numero di build atteso: se l'ultima Beta è un'altra, si ferma.
- Ogni build ha anche l'installer `Clipping-Setup-<build>.exe`. La promozione lo copia
  in `Clipping-Setup.exe`: link fisso da dare, sempre l'ultima stabile:
  <https://github.com/CrashWho/Clipping-App/releases/download/aggiornamenti/Clipping-Setup.exe>
- Il repo è pubblico: chi lo trova può scaricare anche le Beta.
- Non cancellare né rinominare la Release `aggiornamenti`: le app guardano lì.
- Nella Release restano gli ultimi 3 zip e installer, più quelli della build stabile.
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

## Passaggio dal server a GitHub (una volta sola)

Le app fino alla build 217 guardano solo `update.vanillacraft.it`. L'indirizzo
è dentro l'exe: per spostarle serve una build ponte, pubblicata ancora sul
server ma che da lì in poi guarda GitHub.

1. Variabile `UPDATE_URL` = indirizzo della tabella sopra.
2. Con i workflow vecchi: Actions → **ci**, poi **promuovi a stabile**. È il ponte.
3. Unire i workflow nuovi. Da qui le build vanno solo su GitHub.
4. Spegnere il server quando tutti hanno il ponte. Chi lo salta reinstalla da
   `Clipping-Setup.exe`.
