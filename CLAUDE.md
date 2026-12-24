# TerraGen

Application Rust (egui) : une zone de France choisie sur une carte devient un `.schem` à l'échelle 1:1, en projection BuildTheEarth.

## Commandes

```bash
cargo build --release --examples --bins
cargo test --release
cargo test --release --test mesures -- --ignored --nocapture   # banc sur les zones de référence, cache froid puis chaud
TERRAGEN_VAGUE=0-47 cargo test --release --test vagues -- --ignored --nocapture   # lieux au hasard en France, anomalies signalées
cargo clippy --release
cargo fmt -p terragen          # jamais sur crates/mc-exporter
./target/release/terragen gen out/zone.schem <lat,lon> <lat,lon> <lat,lon>...
```

Contrôle visuel, à faire après tout changement de rendu :

```bash
# Vue 3D : lacet 0 = face sud ; [x y z] = point visé ; [recul] = coupe ce qui est devant
./target/release/examples/vue <in.schem> <out.png> <lacet> <tangage> [zoom] [x y z] [recul]
# Sous les arbres : VUE_HAUT coupe tout ce qui dépasse cette couche
VUE_HAUT=9 ./target/release/examples/vue <in.schem> <out.png> 200 30 6
# Mesures de toutes les plantes
./target/release/examples/flore
# Garde chaque façade redressée avec ce qui y a été lu
TERRAGEN_FACADES=<dossier existant> ./target/release/terragen gen ...
# Élévation de chaque pont : les deux faces relevées, puis ce qui est construit
TERRAGEN_PONTS=<dossier existant> ./target/release/terragen gen ...
# Sans l'eau, pour voir le fond
VUE_SEC=1 ./target/release/examples/vue <in.schem> <out.png> 0 89 1.5
# Où passe le temps, étape par étape et serveur par serveur
TERRAGEN_TEMPS=1 ./target/release/terragen gen ...
```

Zones de référence :
- Place de Montmartre : `48.8862,2.3385 48.8862,2.3405 48.8874,2.3405 48.8874,2.3385`
- Butte et Sacré-Cœur : `48.8846,2.3418 48.8846,2.3444 48.8876,2.3444 48.8876,2.3418`

## Organisation

| Fichier | Rôle |
|---|---|
| `src/build.rs` | assemble tout : relief, emprises, sol, bâtiments, arbres → `Scene` |
| `src/ground.rs`, `relief.rs`, `water.rs`, `street.rs` | sol, terrasses et murs, eau, rues et bordures |
| `src/wild.rs` | roche, neige, plages : ce qui les distingue, matière des falaises et du sable |
| `src/seabed.rs` | fond de l'eau : profondeur et rochers du SHOM, marée de la photo, sable, vase, herbiers |
| `src/bridge.rs` | ponts : tablier, piles, arches, treillis, câbles, garde-corps, d’après le nuage de points |
| `src/cloud.rs` | nuage de points LiDAR HD, lu par morceaux (COPC), le long des ponts seulement |
| `src/house.rs` | murs, fenêtres, toits ; `copy` (façade photographiée), `imitate` (voisin) |
| `src/roof.rs` | toits : points du LiDAR → pans plans, redressés sur les façades |
| `src/bays.rs` | fenêtres lues → grille d’étages et de travées |
| `src/photo.rs` | photos Panoramax : recalage sur la ligne de toits du LiDAR, redressement, lecture |
| `src/trees.rs` | arbres du LiDAR → modèles de `assets/arbres.json.gz` |
| `src/flora.rs` | mesure chaque plante du jeu : couleur, hauteur, densité, teinte des pétales |
| `src/plants.rs` | herbes sauvages, buissons, champs (parcelles du RPG) |
| `src/palette.rs` | couleur des blocs (OKLab), dégradés (`shades`) |
| `src/ign.rs` | couches de l'IGN et d'OpenStreetMap |
| `src/net.rs` | téléchargements, limites de chaque serveur, cache disque (`~/.cache/terragen`, `%LOCALAPPDATA%\terragen`) |
| `src/job.rs`, `par.rs` | annulation, calcul sur tous les cœurs |
| `src/estimate.rs`, `trace.rs` | durée probable d'une zone, mesures |
| `src/projection.rs` | projection BTE, portée de Terra++ |
| `src/schem.rs`, `gzip.rs` | écriture du `.schem`, compression |
| `src/sketch.rs` | relecture du `.schem` au fil de l'eau pour l'aperçu 3D, et son modèle réduit pour les zones immenses |
| `src/app.rs`, `map.rs` | interface, carte |
| `crates/mc-exporter` | copie du dépôt MC Exporter (modèles de blocs, aperçu 3D) |

## Règles de construction

- Un bloc se choisit pour sa **couleur**, jamais pour son nom ni ce qu'il représente.
- Pas de mélange aléatoire sur un mur : dégradé vertical sombre → clair → sombre, tous les blocs de la même teinte. « Sombre » = le plus sombre de sa teinte.
- Herbe : uniquement le dégradé de blocs déjà défini, peu de terre, pas de bûches.
- Plantes : choisies pour leur couleur et leur hauteur, même si l'empilement est impossible en survie. Un genre par endroit, jamais tous mélangés.
- Buisson : un bloc de feuilles posé au sol, entouré de plantes de sa teinte.
- Chemins : une seule ligne de dalles à chaque marche. Bordures et passages piétons : escaliers enfoncés dans le sol.
- Terrasses : vrai mur et garde-corps. Eau : vraie profondeur.
- Ponts : une pile n'existe que si ses faces sont dans le relevé, jamais à intervalle régulier. Sinon, l'app le signale.
- Bâtiments : pas d'intérieur, blocs sombres derrière les fenêtres.
- Fenêtres : trappes de fer et barres de l'End, ou murets `tall` d'un seul côté dans la teinte du mur.
- Mur sans photo lisible : imite le voisin photographié côté rue, reste nu côté cour.
- Églises et monuments : jamais de fenêtres ni de portes d'immeuble.
- Pas de motif répété partout : ce qui est visible doit venir des données.

## Pièges

- `trapdoor[facing=north,open=true]` : le panneau est du côté **sud** de la case.
- Les photos doivent rester compressées en mémoire : des centaines de vues ouvertes saturent la RAM.
- Aperçu 3D : ne jamais déplier un `.schem` bloc par bloc (`mc_exporter::schem::load`), une montagne de 760 blocs de haut y prenait 6 Go. Passer par `minecraft::load`.
- Overpass refuse les demandes rapprochées, d'où les relances espacées dans `ign::openstreetmap`.
- L'IGN renvoie parfois ses erreurs en XML avec un code 200, et laisse parfois une image deux minutes sans réponse.
- `panoramax.openstreetmap.fr` admet une soixantaine de photos d'affilée, puis une par seconde : c'est ce qui dure le plus à froid.
- D'où `photo::choose` : les photos se choisissent mur par mur avant le téléchargement. Ne pas tout redemander.
- Sous un pont, le LiDAR voit aussi les camions (jusqu'à 4,5 m), les bateaux et les arbres : voir `TRUCK` et le test `piles_relevees_seulement`.
- Ponts en maçonnerie : les piles se lisent aux avant-becs (en plan), les arches s'ajustent sur les points de rive, et les demi-lunes du parapet trahissent des piles cachées. Un bateau arrêté sous l'arche ressemble à une pile. Après une retouche, revoir les ponts de l'île de la Cité, Chaumont, Garabit, Pont de Pierre et Aquitaine.
- Nature : CoSIA range roche, sable et éboulis ensemble (« sol nu »), lit une falaise à l'ombre comme de l'eau et un tablier de pont comme du sol dur. C'est le relief qui tranche (`wild::sort`). Après une retouche, revoir Étretat, Ploumanac'h, l'aiguille du Midi, la dune du Pilat, Millau et des plages de ville (Biarritz, Saint-Malo, Nice) ; Montmartre ne doit pas changer.
- Fonds marins : le SHOM ne donne ses altitudes qu'en image colorée et ombrée (le format brut de son serveur est vide de sens). `seabed::read` lit l'altitude dans la teinte et le relief dans la clarté ; certaines teintes couvrent plusieurs mètres. Pas de relevé à La Baule ni au large de Ploumanac'h : la profondeur y est estimée. Après une retouche, revoir Donnant (Belle-Île), Pampelonne (herbiers), Palombaggia, Nice, Biarritz, La Baule et la Seine au Pont Neuf.
- Le niveau de la mer est celui de la photo (`seabed::tide`), sinon la plage finit en haut d'un mur.
- Le modèle de terrain de l'IGN prend parfois un arc métallique pour du sol (Garabit).
- Un fil se lance avec `par::spawn`, sinon l'annulation ne l'atteint pas ; pas de `job::check` sous verrou.
- Pas de LiDAR HD partout (Belle-Île par exemple) : l'ancien relief est fusionné dans les mêmes grilles, mais il est faux de plusieurs mètres sur l'eau. Là (`Site::coarse`), c'est CoSIA qui situe la mer.
- `Scene::y_range` doit couvrir tout nouveau bloc ajouté.
- Hors de la sélection, le `.schem` contient de l'air : le collage se fait avec `//paste -o -a`, sinon l'air efface les alentours.

## Conventions

- Commentaires, interface et messages en français ; README en anglais.
- Commentaires courts, qui disent pourquoi.
- Ne pas versionner `out/`, `cache/`, `arbres/`, ni aucune texture de Minecraft.
- Commits sans ligne de co-auteur ni mention d'outil.

## Publier une version

Changer `version` dans `Cargo.toml`, pousser `main`, attendre que la compilation passe, puis créer la release `vX.Y.Z` : GitHub Actions y joint les exécutables Windows et Linux.
