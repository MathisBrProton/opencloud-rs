# opencloud-rs

Client desktop natif en **Rust** pour **OpenCloud / oCIS**, conçu pour remplacer le client Qt/C++ officiel (`opencloud-eu/desktop`) avec :

- **Empreinte mémoire minimale** (~5–15 Mo de RAM au repos au lieu de ~166–255 Mo pour Qt6).
- **Synchro temps réel < 500 ms** via le flux **Server-Sent Events** OpenCloud (`/ocs/v2.php/apps/notifications/api/v1/notifications/sse`) + **HTTP/2** persistant.
- **Zéro bug sur les rafales** : watcher natif + coalescing/debounce par chemin (`Create + Delete` annulés) + détection des verrous Windows + écriture atomique.
- **Parcours d'arbre ciblé par ETag** : vérifie l'ETag racine en 1 requête et ne descend que dans les dossiers modifiés.
- **TUS 1.0.0** pour les gros fichiers avec reprise automatique sur coupure.
- **Double backend** : synchronisation locale complète (`local`) ou **Windows Cloud Filter API (`vfs`)** natif (`cldapi.dll`).

## Architecture du workspace

| Crate | Rôle |
|---|---|
| `oc-protocol` | WebFinger, OIDC PKCE (`OpenCloudDesktop`), trousseau OS (`keyring`), Capabilities, LibreGraph Spaces, WebDAV (`PROPFIND`/`GET`/`PUT`/`MKCOL`/`MOVE`/`DELETE`), TUS 1.0.0, SSE |
| `oc-core` | Journal SQLite WAL, `.syncignore`, watcher + coalescer, gestion conflits, planner 3-way topologique, `SyncEngine` |
| `oc-vfs-win` | Intégration native Windows Cloud Filter API (`CfRegisterSyncRoot`, `CfConnectSyncRoot`, `FETCH_DATA` streaming, déshydratation, pin states) |
| `oc-daemon` | Binaire `opencloud-rs` (CLI, IPC local, icône tray native Win32 sans Qt ni WebView) |

## Utilisation rapide

```powershell
# 1. Vérifier les capacités du serveur
opencloud-rs probe https://cloud.example.org

# 2. Connexion OIDC PKCE (ouvre le navigateur, stocke le token dans le trousseau Windows)
opencloud-rs login https://cloud.example.org

# 3. Lister les Spaces disponibles
opencloud-rs spaces

# 4. Ajouter un Space à synchroniser (mode local ou vfs)
opencloud-rs add-space --space-id "<SPACE_ID>" --path "C:\Users\brevet\OpenCloudRS" --mode local

# 5. Lancer le daemon avec icône tray
opencloud-rs daemon

# Autres commandes utiles :
opencloud-rs status
opencloud-rs share "C:\Users\brevet\OpenCloudRS\document.pdf"
```

## Build & Tests

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu test --workspace
cargo +1.99.1-x86_64-pc-windows-gnu build --release
```
