# Phase 3 du moteur natif BDL

Base `c19bca3`, branche `bdl/floresta-hybrid`. Le moteur de minage reste réservé à regtest. Aucun déploiement, changement de service ou accès aux bases de production. Conserver Bitcoin Core pour les pools de production.

## Preuves et reprise

Dans `floresta-wire/src/p2p_wire/node/local_proofs`, le gestionnaire conserve une preuve groupée rustreexo et les feuilles dans l’ordre des cibles. Il vérifie la preuve contre les racines, extrait et vérifie le sous-ensemble des entrées, applique les suppressions et ajouts du bloc puis contrôle le résultat contre l’accumulateur de Floresta. Une entrée non prouvable exclut le paquet du modèle. La soumission locale renvoie `unavailable-utreexo-proof` si les entrées ne peuvent être établies.

| Variable du processus regtest | Défaut | Bornes |
| --- | ---: | ---: |
| FLORESTA_PROOF_COINS | 128 | 2 à 2 048 |
| FLORESTA_PROOF_DEPTH | 64 | 2 à 2 048 |

Conserver les mêmes valeurs entre redémarrages. La profondeur détermine le calcul des noms de fichiers et concerne le retour en arrière. L’âge des feuilles suivies est indépendant de cette profondeur. Les premières sorties admissibles sont retenues jusqu’au plafond, avec arrêt des ajouts coinbase dès que la moitié du quota total est atteinte. Scripts de 256 octets au maximum pour les nouvelles feuilles locales. Les autres sorties participent toujours à l’accumulateur. Une dépense libère sa place. Cette politique ne couvre pas tous les UTXO d’un portefeuille.

Le répertoire `mining-proofs-v1` contient des enregistrements BDLPRF01, hauteur, accumulateur, preuve, feuilles, bloc et somme SHA-256. La somme détecte une altération accidentelle. La référence de confiance reste la chaîne validée. Un fichier est limité à 8 000 000 octets, avec profondeur + 1 emplacements circulaires et les fichiers de travail. Prévoir de la place supplémentaire pour les sauvegardes et les instantanés Btrfs.

1. Écrire et synchroniser `writing`, renommer en `pending`, synchroniser le répertoire.
2. Connecter le bloc par Floresta et synchroniser les fichiers de chaîne, y compris les données de l’accumulateur.
3. Vérifier la concordance de la hauteur validée, du hash et des racines puis publier le fichier numéroté.
4. Au démarrage, essayer le journal en attente, l’emplacement courant puis `recovery.snap`. Une sauvegarde de même hauteur doit également correspondre à la chaîne et passer les contrôles de preuve et d’intégrité.

Pour récupérer une preuve perdue, arrêter le démon de test et déposer une copie intacte du fichier de la pointe validée sous `mining-proofs-v1/recovery.snap`. Redémarrer puis contrôler la pointe, les racines et la sélection de la dépense. Sans copie conforme, le suivi repart avec les racines actives et aucune ancienne feuille. Pour récupérer un historique plus long, rejouer les blocs et preuves depuis une source vérifiable dans un nouveau répertoire isolé. Aucun téléchargement automatique de preuve arbitraire. Ne jamais substituer une ancienne racine à celle de la chaîne.

Le journal protège les points de reprise des preuves. Les fichiers mappés de la chaîne restent gérés par FlatChainStore. Il n’existe pas de transaction globale couvrant tous ces fichiers et une branche entière. Après une erreur de publication, vérifier la hauteur validée avant toute nouvelle soumission. Une défaillance au milieu d’une écriture de chaîne peut nécessiter la récupération de la base elle-même.

## Réorganisations, modèles et diffusion

Une branche concurrente à la fois, soumise dans l’ordre par RPC. Contrôle du travail, du temps médian de la branche, des scripts et des preuves avant publication des en-têtes. Sur regtest à difficulté fixe, il faut dépasser la longueur active. Avant cela la réponse est `inconclusive-not-best-prevblk`. Les branches hors fenêtre, y compris une bifurcation au bloc de genèse, renvoient `reorg-history-unavailable`. Limite de 16 000 000 octets sérialisés par branche pour la préparation. Après reconnexion, les transactions déconnectées et les candidates restantes sont réévaluées. Les orphelines non prouvables sont écartées. Le mempool est volatil et son admission initiale reste structurelle. Une admission ne garantit pas la possibilité de miner la transaction. La voie P2P met à jour les preuves, mais la réadmission complète après réorganisation est testée sur la voie RPC.

Le classement par frais cumulés sur poids inclut les ancêtres, puis les insère avant leurs enfants. Le taux initial reste fixe après sélection des parents communs. Les graphes profonds peuvent coûter un temps quadratique. Le modèle réserve 4 000 unités de poids et 4 000 unités de coût sigops pour la coinbase sur les plafonds de 4 000 000 et 80 000. Le contrôle final du bloc reste obligatoire. Le longpoll surveille la pointe et les admissions RPC toutes les 250 ms, pendant 30 s maximum, avec huit attentes simultanées.

Chaque pair a une limite de 16 annonces en attente et 8 000 000 octets sérialisés, avec cache de service borné et blocs partagés par Arc. Les annonces excédentaires peuvent être perdues. La reconnexion rejoue le cache récent, limité à la pointe restaurée juste après un redémarrage. Ces limites ne mesurent pas la taille des objets Rust en mémoire.

## Reproduction depuis la racine du dépôt

Le banc utilise les modules BDL installés localement, un répertoire temporaire par chaîne, des cookies temporaires et des ports de boucle locale. Il faut Python avec les assertions activées. Les comparaisons et le banc hybride utilisent bitcoind. Namecoin est requis pour AuxPoW. Le moteur Rust utilise les bibliothèques de validation de Floresta, sans appel au démon Bitcoin Core.

```sh
cargo fmt --all -- --check
cargo clippy --locked -j1 -p floresta-node -p floresta-wire -p floresta-rpc -p floresta-mempool -p floresta-domain -p floresta-chain --lib -- -D warnings
cargo test --locked -j1 -p floresta-node -p floresta-chain --lib -- --include-ignored --test-threads=1
cargo test --locked -j1 -p floresta-mempool --lib -- --test-threads=1
cargo test --locked -j1 -p floresta-wire --lib -- 'peer::tests::' 'node::blocks::' 'node::local_proofs::' --test-threads=1
env CARGO_BUILD_JOBS=1 cargo build --locked --release -p florestad
env CARGO_BUILD_JOBS=1 cargo build --locked --release -p floresta-cli
python3 -EBu contrib/bdl/resilience.py target/release/florestad
python3 -EBu contrib/bdl/native_test.py target/release/florestad --compare --merged --fees --p2p
env PATH='' /usr/bin/python3 -EBu contrib/bdl/native_test.py target/release/florestad --merged
python3 -EBu contrib/bdl/regtest.py target/release/florestad
python3 -EBu contrib/bdl/endurance.py target/release/florestad
```

## Résultats du 27 décembre 2026

Formatage global, Clippy des bibliothèques indiquées avec avertissements bloquants et deux compilations release séparées réussis. 194 tests chaîne, 41 nœud, 10 mempool et 25 tests réseau ciblés réussis. 110 tests réseau hors filtre. Les tests réseau ont nécessité de compléter les deux accesseurs de la chaîne de test pour permettre l’ouverture du gestionnaire.

- Le test de charge a révélé une double dépense de parent confirmé que le contrôle des enfants en mémoire laissait passer. Un index des outpoints réservés corrige ce cas. Le bloc de 271 transactions, dont 270 en chaîne et une indépendante prioritaire, totalise 66 124 unités de poids hors coinbase et 77 000 sat de frais. Modèle obtenu en 22,223 ms sur cet essai. Les deux nœuds acceptent le bloc. L’orpheline est exclue.
- Réorganisations RPC de profondeurs 1, 3 et 6, restauration, réadmission et nouvelle dépense, contrôle des racines après redémarrage, refus hors historique. Réveil du longpoll sur admission et changement de pointe.
- Deux pairs Core distincts en boucle locale ont rejoint la pointe après cinq blocs successifs, sur deux cycles avec déconnexion et redémarrage du démon. Pas de test de saturation WAN.
- Écriture vers /dev/full dans le seul fichier de travail temporaire, erreur de chemin, contrôle de la pointe avant nouvelle tentative, SIGKILL après réponse, simulation du renommage manquant et du fichier partiel, restauration d’une copie après troncature de l’enregistrement. Ces essais ne couvrent pas un disque physiquement plein pendant la mise à jour des fichiers mappés.
- Stratum V1 BDL en solo et avec AuxPoW Namecoin, dont un passage sans bitcoind lancé par le banc avec PATH vide. Régression hybride réussie, y compris bloc auxiliaire seul. Les clients sont logiciels. Aucun Bitaxe ou NerdMiner physique testé.
- Rejets des blocs invalides, signature invalide refusée par les deux nœuds, dépense et enfant avec 30 000 sat de frais, preuve réutilisée après redémarrage. Core sert de référence pour les blocs Bitcoin. Il ne valide pas les racines Utreexo.
- Un second essai de bifurcation inclut une dépense concurrente sur la branche gagnante. La transaction déconnectée est absente du mempool et du modèle suivant.

### Endurance

Deux passages de 10 000 blocs, chacun avec validation indépendante de chaque bloc par Core. Les modèles sont comparés toutes les 500 hauteurs sur bits, hauteur, cible, temps minimal et valeur de coinbase. Les pointes et racines Floresta sont relues après les cinq reprises aux hauteurs 100, 550, 601, 2 500 et 7 500. Arrêts SIGKILL à 550 et 2 500 après réponse RPC. Dépense signée de la coinbase 1 au bloc 601 avec 10 000 sat de frais. Les 9 999 autres blocs ne contiennent que la coinbase.

| Mesure du démon ou du banc | Premier passage avec compilation concurrente | Release finale sans compilation concurrente |
| --- | ---: | ---: |
| Durée du banc avec Core et reprises | 482,47 s | 240,99 s |
| CPU Floresta échantillonné avant arrêts | 60,15 s | 59,28 s |
| Pic RSS des processus successifs | 52 424 Kio | 52 904 Kio |
| Allocation finale du répertoire Floresta | 41 357 312 octets | 41 357 312 octets |
| getblocktemplate médiane / p95 / max en ms | 1,187 / 4,327 / 347,179 | 0,744 / 2,637 / 82,471 |
| submitblock médiane / p95 / max en ms | 19,527 / 42,735 / 409,095 | 10,251 / 19,778 / 89,037 |

Au lancement final, RSS de 50 792 Kio et 37 765 120 octets alloués. Mesures via /proc et st_blocks, sans estimation des écritures physiques ou de l’amplification Btrfs. Les latences incluent le transport HTTP local. Les deux versions et la charge concurrente diffèrent. Aucune conclusion causale sur leur écart. La compilation sur la machine partagée a saturé la mémoire d’échange. Sérialiser les compilations et les essais sur Pool OS. L’impact sur les autres services n’a pas été instrumenté.

Les seuils mémoire sont respectés dans ce scénario. La charge avec blocs pleins, nombreux pairs, portefeuille actif et gros mempool reste à mesurer. La couverture partielle des preuves, les limites de réorganisation et la reprise non atomique de l’ensemble des fichiers de chaîne bloquent le remplacement intégral de Core en production.
