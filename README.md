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

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu clippy --workspace --all-targets -- -D warnings
cargo +1.99.1-x86_64-pc-windows-gnu test --workspace
```
