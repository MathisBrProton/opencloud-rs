# opencloud-rs

Client desktop complet et natif en **Rust** pour **OpenCloud / oCIS**, conçu pour remplacer `opencloud-eu/desktop` (Qt/C++) avec :

- **Empreinte mémoire minimale** (~5–15 Mo de RAM en arrière-plan pour `opencloud-rs-app.exe` au lieu de ~167–260 Mo pour Qt6). L'interface graphique (`opencloud-rs-ui.exe`) ne charge sa mémoire OpenGL que lorsqu'elle est ouverte et la libère intégralement à la fermeture.
- **Synchro temps réel < 500 ms** via le flux **Server-Sent Events** OpenCloud (`/ocs/v2.php/apps/notifications/api/v1/notifications/sse`) + **HTTP/2** persistant.
- **Zéro bug sur les rafales** : watcher natif + coalescing/debounce par chemin (`Create + Delete` annulés) + détection des verrous Windows + écriture atomique.
- **Parcours d'arbre ciblé par ETag** : vérifie l'ETag racine en 1 requête et ne descend que dans les dossiers modifiés.
- **TUS 1.0.0** pour les gros fichiers avec reprise automatique sur coupure.
- **Double backend** : synchronisation locale complète (`local`) ou **Windows Cloud Filter API (`vfs`)** natif (`cldapi.dll`).
- **Expérience Desktop Windows complète** :
  - `opencloud-rs-app.exe` : app Windows sans fenêtre console, instance unique, icône tray dynamique (Bleu/Cyan/Ambre/Rouge), clic gauche ouvre l'UI, menu contextuel complet en français.
  - `opencloud-rs-ui.exe` : interface graphique native `eframe`/`egui` (Activité temps réel, Espaces + sélecteur de dossier + VFS, Partage rapide glisser-déposer, Connexion OIDC navigateur, Paramètres démarrage Windows & menu clic-droit Explorateur, éditeur `.syncignore`).
  - `opencloud-rs.exe` : CLI complète (`probe`, `login`, `spaces`, `add-space`, `sync`, `daemon`, `ui`, `status`, `pause`, `resume`, `share --copy`, `autostart`, `context-menu`, `vfs`).

## Architecture du workspace

| Crate | Rôle |
|---|---|
| `oc-protocol` | WebFinger, OIDC PKCE (`OpenCloudDesktop`), trousseau OS (`keyring`), Capabilities, LibreGraph Spaces, WebDAV, TUS 1.0.0, SSE |
| `oc-core` | Journal SQLite WAL, `ActivityLog`, `.syncignore`, watcher + coalescer, gestion conflits, planner 3-way, `SyncEngine`, intégration Windows (Registre/Presse-papiers) |
| `oc-vfs-win` | Intégration native Windows Cloud Filter API (`CfRegisterSyncRoot`, `CfConnectSyncRoot`, `FETCH_DATA` streaming, déshydratation, pin states) |
| `oc-daemon` | `opencloud-rs-app.exe` (app desktop arrière-plan + tray) & `opencloud-rs.exe` (CLI) |
| `oc-ui` | `opencloud-rs-ui.exe` (interface graphique native `eframe`/`egui`) |

## Build & Installation Windows

```powershell
# Compiler en release
cargo +1.99.1-x86_64-pc-windows-gnu build --release

# Installer dans %LOCALAPPDATA%\Programs\OpenCloudRS + raccourci Menu Démarrer
.\scripts\install-windows.ps1 -AddToPath -Launch
```

## Tests & Qualité

Suite complète (lint, tests unitaires, intégration sur serveur simulé, puis scénarios bout en
bout sur un vrai serveur OpenCloud jetable) :

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File testenv/run-tests.ps1
```

Options : `-Filter office` (scénarios dont le nom contient « office »), `-KeepServer` (laisse le
serveur tourner pour les relances suivantes).

### Serveur OpenCloud de test

`testenv/opencloud-test.ps1 start|stop|restart|status` lance l'image
`opencloudeu/opencloud-rolling` dans Docker (distribution WSL `Ubuntu`, autre via
`OC_TEST_WSL_DISTRO`). Le serveur est prêt en 2 à 3 s sur `https://localhost:9200`, avec un
certificat auto-signé et toutes ses données en RAM (tmpfs) : chaque démarrage repart de zéro.
Comptes : `admin` / `admin`, plus les utilisateurs de démonstration (`alan`, `mary`…, mot de
passe `demo`). L'authentification Basic n'est active que sur ce serveur de test.

### Scénarios bout en bout (`crates/oc-core/tests/e2e_opencloud.rs`)

Chaque scénario crée son propre espace projet, y dépose de fausses données métier (accents,
`%`, `_`, `#`, fichiers vides, gros fichiers TUS…) et vérifie, via un client WebDAV
indépendant, que serveur et disque contiennent exactement la même chose, puis que deux passes
de plus ne font rien. Ils couvrent notamment :

- téléchargement et envoi initiaux, modifications et suppressions des deux côtés ;
- conflits (copie locale conservée, jamais envoyée), conflits fichier/dossier ;
- renommages et déplacements : serveur (appliqués localement sans retransfert), locaux hors
  ligne (MOVE serveur), en direct par le watcher, changement de casse seule ;
- enregistrement façon Office, modification puis renommage immédiat ;
- dossier supprimé d'un côté pendant qu'on y ajoute un fichier de l'autre ;
- garde-fou anti-suppression massive (en direct et hors ligne) ;
- membre en lecture seule (rien d'abîmé sur le serveur, rien de perdu en local) ;
- changement serveur pendant un envoi, identité des fichiers après envoi, `.syncignore`
  modifié en cours de route, notification SSE.

Lancement manuel, serveur démarré :

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu test -p oc-core --test e2e_opencloud -- --ignored
```
