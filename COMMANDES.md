# Commandes de Satoscope

Toutes se tapent dans PowerShell, depuis le dossier du projet. Ce qui est entre
`<...>` est à remplacer, ce qui est entre `[...]` est facultatif.

| Je veux | Commande |
|---|---|
| Télécharger des blocs | `index_chain` (section 1) |
| Regarder une adresse | `query` (section 2) |
| Refaire les groupes d'adresses | `index_chain regroup` (section 3) |
| Contrôler ou comparer des index | `hash_store` (section 4) |
| Mesurer la vitesse | `time_queries`, `cargo bench` (section 5) |
| Vérifier le code | `cargo test` et les autres (section 7) |

## 1. Télécharger des blocs

```powershell
cargo run --release -p ingest --example index_chain -- seeds 16 "$HOME\satoscope-index" bitcoin 100000 4
```

Les valeurs se tapent dans cet ordre. Pour en donner une, il faut donner toutes
celles d'avant.

| # | Valeur | Dans l'exemple | Par défaut |
|---|---|---|---|
| 1 | `seeds` : des pairs publics | `seeds` | `seeds` |
| 2 | fenêtre, sans effet avec `seeds` | `16` | `16` |
| 3 | dossier de l'index | `"$HOME\satoscope-index"` | aucune |
| 4 | réseau | `bitcoin` | aucune |
| 5 | dernier bloc, ou `tip` pour suivre la chaîne sans s'arrêter | `100000` | aucune |
| 6 | mémoire maximale, en Go | `4` | aucune |
| 7 | transactions par sauvegarde | | `200000`, ou moins si la mémoire est petite |
| 8 | nombre minimum de pairs en même temps | | `100` |

- **Arrêter** : Ctrl+C. Ce qui est fait est sauvegardé.
- **Reprendre** : relancer la même commande, avec le même dossier.

## 2. Regarder une adresse

```powershell
cargo run --release -p query -- <adresse ou numéro> "$HOME\satoscope-index" 1
```

Affiche le solde, les transactions, les ancêtres et les héritiers. Le `1` est la
mémoire en Go. La commande ne fait que lire l'index.

| Option | Effet |
|---|---|
| `--all` | affiche toutes les lignes, au lieu des premières et des dernières |
| `--details` | affiche les vraies adresses et les txids. Télécharge des blocs chez des pairs publics, qui voient lesquels sont demandés |

Exemples :

```powershell
cargo run --release -p query -- 9 "$HOME\satoscope-index" 1
```

```powershell
cargo run --release -p query -- 12higDjoCCNXSA95xZMWUdPvXNmkAduhWv "$HOME\satoscope-index" 1 --all
```

## 3. Refaire les groupes d'adresses

```powershell
cargo run --release -p ingest --example index_chain -- regroup "$HOME\satoscope-index" 4
```

Utile seulement après avoir changé `coinjoin_min` dans le fichier de réglages.
Ne télécharge rien. À lancer quand aucune synchronisation ne tourne.

## 4. Contrôler ou comparer des index

Afficher le dernier bloc et une empreinte de chaque table :

```powershell
cargo run --profile profiling -p ingest --example hash_store -- engine "$HOME\satoscope-index" 1
```

Comparer deux index qui s'arrêtent au même bloc :

```powershell
cargo run --profile profiling -p ingest --example hash_store -- compare <dossier-a> <dossier-b> 1
```

À lancer quand aucune synchronisation n'écrit dans ces dossiers.

## 5. Mesurer la vitesse

Sur ton index, avec une ou plusieurs adresses :

```powershell
cargo run --release -p query --example time_queries -- "$HOME\satoscope-index" 1 <adresse>
```

Sur des chaînes générées, sans index :

```powershell
cargo bench -p query
```

## 6. Afficher la version

```powershell
cargo run --release -p ingest --example index_chain -- --version
```

```powershell
cargo run --release -p query -- --version
```

## 7. Pour le développement

| Commande | Effet |
|---|---|
| `cargo build --release --workspace` | compile les bibliothèques et `query` |
| `cargo format` | met le code en forme (modifie les fichiers) |
| `cargo format-check` | vérifie la mise en forme |
| `cargo run-clippy` | cherche les erreurs courantes |
| `cargo check-workspace` | vérifie que tout compile, sans créer de programme |
| `cargo test-workspace` | lance tous les tests normaux |

Les commandes avec un tiret, comme `cargo run-clippy`, sont des raccourcis du
projet, définis dans `.cargo/config.toml`.

### Avec un pair

Afficher pendant 90 secondes les messages d'un pair public :

```powershell
cargo run -p ingest --example sniff -- <ip-du-pair>:8333
```

### Avec la chaîne de test (Docker)

Réservé aux tests de développement. Satoscope n'en a pas besoin pour fonctionner.

| Commande | Effet |
|---|---|
| `docker compose up -d bitcoind` | démarre la chaîne de test |
| `docker compose down` | l'arrête et la supprime |
| `cargo run -p ingest --example handshake` | se connecte à elle et affiche ce qu'elle dit d'elle-même |
| `cargo run -p ingest --example fetch` | télécharge ses blocs sans rien garder |
| `cargo test -p ingest -- --include-ignored` | lance aussi les tests longs et ceux qui ont besoin d'elle |

Deux scripts demandent un shell Unix, comme Git Bash :

| Commande | Effet |
|---|---|
| `./scripts/mine.sh` | ajoute des blocs à la chaîne de test |
| `./scripts/dump-fixture.sh` | remplace `crates/ingest/fixtures/regtest-chain.hex` par les blocs de la chaîne de test |

## 8. Taper moins : le fichier de réglages

Satoscope lit `~/.config/satoscope/satoscope.toml` s'il existe. Il ne le crée
pas. Pour le créer :

```powershell
New-Item -ItemType Directory -Force "$HOME\.config\satoscope"
```

```powershell
notepad "$HOME\.config\satoscope\satoscope.toml"
```

Contenu possible :

```toml
folder = "~/satoscope-index"
network = "bitcoin"
last_height = 100000
memory_gb = 4
```

Les commandes deviennent alors :

```powershell
cargo run --release -p ingest --example index_chain
```

```powershell
cargo run --release -p query -- <adresse ou numéro>
```

Ce qui est tapé l'emporte sur le fichier. Les autres réglages possibles sont
`addr`, `window`, `batch_txs`, `peers` et `coinjoin_min`.
