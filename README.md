# OpenCloud RS

Client de synchronisation **OpenCloud** natif pour **Windows**, écrit en **Rust** : léger,
rapide, et pensé pour s'intégrer à Windows 11 comme une application du système.

> Projet personnel, non affilié à OpenCloud GmbH. Il peut cohabiter avec le client officiel
> [OpenCloud Desktop](https://github.com/opencloud-eu/desktop) : on peut revenir à celui-ci à
> tout moment.

## Fonctionnalités

- **Fichiers à la demande** (Windows Cloud Files) : tout apparaît dans l'Explorateur, rien
  n'occupe d'espace tant qu'on ne l'ouvre pas ; « Toujours conserver » et « Libérer de
  l'espace » comme avec OneDrive. Ou bien synchronisation complète sur le disque.
- **Temps réel** : les changements du serveur arrivent par son flux d'événements, ceux du PC
  par la surveillance du disque ; une vérification complète passe en filet de sécurité.
- **Conflits réglés clairement** : les deux versions côte à côte, puis « Les deux », « Ma
  version » ou « La version du serveur ». Rien n'est perdu.
- **Récupération** : versions précédentes d'un fichier et corbeille du serveur, depuis
  l'application ou le clic droit de l'Explorateur.
- **Partage** : lien public avec droits (lecture, modification, dépôt), date d'expiration et
  mot de passe.
- **Notifications Windows** : conflit, suppression massive bloquée, espace plein, session
  expirée ; un clic ouvre le bon écran.
- **Fiabilité** : garde-fou contre les suppressions massives, reprise des gros envois (TUS),
  vérification SHA-1 des fichiers reçus, aucun envoi d'une copie de conflit.
- **Mises à jour automatiques** depuis les versions publiées ici (paquet vérifié par SHA-256).
- **Interface Windows 11** : polices et icônes du système, mode clair ou sombre et couleur
  d'accent de Windows.

## Installation

Téléchargez **`OpenCloudRS-Setup.exe`** depuis la
[dernière version](https://github.com/MathisBrProton/opencloud-rs/releases/latest) et
double-cliquez dessus.

> Le programme n'est pas signé : Windows peut afficher « Windows a protégé votre ordinateur ».
> Cliquez sur *Informations complémentaires* puis *Exécuter quand même*.

L'application s'installe pour l'utilisateur courant (`%LOCALAPPDATA%\Programs\OpenCloudRS`),
sans droits administrateur, avec son raccourci dans le menu Démarrer et son entrée dans
*Paramètres › Applications*, d'où on la désinstalle. Les fichiers synchronisés et les réglages
sont conservés à la désinstallation. Relancer l'installateur d'une version plus récente met
l'application à jour ; `OpenCloudRS-Setup.exe /S` installe sans aucune question.

Au premier lancement, saisissez l'adresse de votre serveur OpenCloud : la connexion se fait
dans votre navigateur, l'application ne voit jamais votre mot de passe.

## Compiler

Chaîne Rust `1.99.1-x86_64-pc-windows-gnu` et `windres` (MinGW-w64) dans le `PATH` :

```powershell
cargo +1.99.1-x86_64-pc-windows-gnu build --release
.\scripts\install-windows.ps1 -Launch
```

`scripts/package-release.ps1` fabrique l'installateur et le paquet d'une version ; pousser une étiquette `v*`
déclenche sa publication par GitHub Actions (`.github/workflows/release.yml`).

## Architecture

| Crate | Rôle |
|---|---|
| `oc-protocol` | WebFinger, OIDC PKCE, trousseau Windows, LibreGraph (espaces, partages), WebDAV, TUS, SSE, versions et corbeille, mises à jour |
| `oc-core` | Journal SQLite, moteur de synchronisation (planification à trois voies), surveillance du disque, règles d'exclusion, conflits, alertes, intégration Windows |
| `oc-vfs-win` | Fichiers à la demande via l'API Cloud Files de Windows |
| `oc-thumb-win` | Miniatures de l'Explorateur pour les fichiers non téléchargés |
| `oc-daemon` | Service d'arrière-plan avec icône de notification (`opencloud-rs-app.exe`) et ligne de commande (`opencloud-rs.exe`) |
| `oc-ui` | Fenêtre de l'application (`opencloud-rs-ui.exe`, `egui`) |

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
