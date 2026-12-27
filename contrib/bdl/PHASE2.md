# Phase 2 — Minage natif Floresta sur regtest

Base de départ `bdl/floresta-hybrid` à `fe64618`. Le nouveau chemin est
réservé à Bitcoin regtest. Le serveur RPC refuse les deux méthodes sur les
autres réseaux. Les services existants et l'installation de solo-v3 restent
inchangés. Pour la production, conserver les démons existants.

## Reproduire les essais

Depuis la racine du dépôt avec Fish, les sources BDL installées sous
`~/.local/lib/bdl-multipool/solo-v3/pool` et les dépendances Rust du projet.

```fish
set -lx CARGO_BUILD_JOBS 1
cargo build --locked --release -p florestad
cargo build --locked --release -p floresta-cli
cargo fmt --all -- --check
cargo clippy --locked -p floresta-node -p floresta-wire -p floresta-rpc --lib -- -D warnings
cargo test --locked -p floresta-node -p floresta-chain --lib -- --include-ignored --test-threads=1
cargo test --locked -p floresta-node -p floresta-chain -p floresta-wire --lib -- 'peer::tests::' 'node::blocks::' --test-threads=1
python3 -EBu contrib/bdl/native_test.py target/release/florestad
env PATH='' /usr/bin/python3 -EBu contrib/bdl/native_test.py target/release/florestad --merged
python3 -EBu contrib/bdl/native_test.py target/release/florestad --compare --merged --fees --p2p
python3 -EBu contrib/bdl/regtest.py target/release/florestad
```

Le premier test natif lance seulement Floresta et le serveur Python BDL.
`--merged` utilise également le vrai `coins-v1/nmc/namecoind` local. Les
options `--compare`, `--fees`, `--p2p` et le banc historique regtest.py
nécessitent bitcoind comme référence, portefeuille de test ou pair. Aucun
RPC externe. Les répertoires, cookies et ports sont temporaires. Les
adresses publiques du test servent uniquement sur regtest.

Le lanceur `native_pool.py` accepte les paramètres `--rpc`, `--cookie`,
`--fee-address`, `--port`, `--difficulty` et éventuellement les trois
paramètres Namecoin décrits par `--help`. Il écoute exclusivement sur
127.0.0.1 et importe directement la session Stratum V1 installée. Les
tests appellent la même fonction listener. Le client exige la sous-version
`/Floresta:`, le réseau regtest, une pointe validée et un modèle cohérent.
Le contrôle IBD est spécifique à ce lanceur car le nœud isolé reste en IBD
au genesis. Aucune usurpation de l'identité Satoshi. Le pool déployé
continue d'utiliser son client habituel.

## Du modèle au bloc

1. `floresta-node/src/json_rpc/mining.rs` exige la règle segwit. Il lit le
   dernier bloc et l'index validé, calcule la hauteur, le temps minimal à
   partir du temps médian, la subvention via Consensus et l'engagement
   témoin avec rust-bitcoin. La difficulté est fixe sur ce regtest. Les
   modes proposal et longpoll ne sont pas disponibles. Le résultat vise les
   champs utilisés par BDL. L'adaptateur conserve le cache BDL de deux secondes.
2. La sélection passe par NodeHandle et la boucle propriétaire du nœud.
   `floresta-mempool/src/mempool.rs` contrôle les conflits locaux et les
   règles sans contexte. L'inclusion exige en plus des sorties connues,
   la maturité, la finalité, les scripts, les montants et une preuve.
   Le sélecteur examine au plus 64 transactions locales, trie par txid
   et reprend les enfants différés après leurs parents. Les indices depends
   commencent à 1. Les frais réels augmentent coinbasevalue. La politique
   locale limite le lot hors coinbase à 60 000 unités de poids et réserve
   4 000 unités de coût sigops. Pas de classement économique par paquet.
3. `floresta-wire/src/p2p_wire/node/local_proofs.rs` conserve en mémoire
   les blocs soumis et validés localement depuis le genesis, dans la limite
   de 512 blocs et de 4 000 000 octets sérialisés. Les structures en RAM
   ont un coût supplémentaire. La reconstruction avec rustreexo MemForest
   réutilise get_block_adds, les feuilles Floresta et le temps médian
   précédant chaque création. Elle exclut les sorties dépensées dans le
   même bloc. Les racines doivent correspondre à celles de la chaîne et
   la preuve doit passer Stump.verify. Une coinbase seule n'a rien à
   supprimer et utilise la preuve vide. Le portefeuille Core ne participe
   pas au calcul des preuves.
4. `node/mining.rs` traite submitblock en série avec les événements P2P.
   La soumission doit prolonger la pointe validée. Contrôles de temps,
   version, bits exacts, travail, préfixe de hauteur minimal, structure,
   racines de Merkle, témoin, poids, sigops, subvention, entrées et scripts
   précèdent la mutation. Le chemin local exige DER et CLTV dès le premier
   bloc pour le regtest moderne, même aux hauteurs historiques de la
   bibliothèque. Les règles du chemin de validation des pairs ne changent
   pas. Sans le moteur de scripts, le chemin local échoue explicitement.
5. Le calcul préalable de l'accumulateur précède accept_header, connect_block,
   flush puis la vérification de la hauteur validée et du hachage actif.
   Le RPC renvoie null uniquement après réussite. Un doublon ou un refus
   renvoie un motif, un échec de transport renvoie une erreur. La réussite
   locale ne garantit pas la réception distante. Le nœud retire les
   transactions incluses et annonce l'en-tête aux pairs prêts. Dans
   `peer.rs`, chaque pair peut demander le dernier bloc annoncé avec
   getdata, en version témoin ou sans témoin.

## Résultats observés

Les deux compilations release séparées, rustfmt et Clippy ont réussi.
Les 194 tests de floresta-chain, les 41 de floresta-node et les 25 tests
ciblés de floresta-wire ont réussi. Les 110 autres tests de floresta-wire
ne font pas partie de cette sélection. Les tests natifs et le banc
historique de phase 1 ont été exécutés avec le binaire de travail.

* Modèle initial comparé à Core sur hauteur, parent, bits, cible, valeur,
  temps minimal, engagement témoin et transactions. Même bloc accepté
  indépendamment. Neuf candidats rejetés sans modifier la pointe ou les
  racines, dont récompense excessive, racine incorrecte, témoin altéré,
  hauteur, version, temps trop ancien ou futur, bits ou travail invalides.
  Doublon détecté. Pointe et racines retrouvées après redémarrage.
* Stratum V1 BTC seul puis BTC/NMC via solo-v3 avec PATH vide. Hachage du
  parent vérifié sur Floresta et progression de Namecoin à 102. Le test
  historique vérifie aussi la soumission auxiliaire seule avec Core.
* Cent blocs de référence importés par submitblock en regtest. Dépense
  SegWit signée d'une coinbase mature et enfant, frais de 10 000 et
  20 000 sat. Engagement identique à Core. Les deux moteurs rejettent
  la signature altérée malgré un engagement recalculé. Surpaiement de
  1 sat refusé. Bloc correct accepté par les deux, mempool local vidé.
  Une dépense suivante est sélectionnée. Après redémarrage, la même
  soumission sans historique est refusée et les racines restent intactes.
* Un pair Core au genesis en IBD n'a pas récupéré le bloc dans le délai.
  Avec un parent récent partagé puis une connexion locale, Core a reçu
  et validé le bloc suivant par P2P seul. Le test déconnecte le pair avant
  arrêt. Un premier essai avec connexion active a nécessité SIGTERM après
  expiration du délai SIGINT. La fermeture sous charge reste à fiabiliser.
* La cause principale de la consommation initiale est FlatChainStore.
  Les capacités par défaut de dix millions sont arrondies à 16 777 216
  entrées. Le calcul de somme de contrôle parcourt les fichiers mappés
  en entier. Les nouvelles bases regtest utilisent 262 144 entrées
  d'en-têtes et 524 288 d'index. Les bases existantes reprennent les
  capacités de leurs métadonnées. Aucune réduction des fichiers existants.
  Sur le même banc regtest au repos, RSS de 1 250 748 à 51 076 Kio et
  allocation du répertoire de 1 270 509 568 à 37 765 120 octets.
  Aucun tick CPU supplémentaire observé sur cinq secondes. Ces mesures
  dépendent des pages résidentes, du système de fichiers et de la charge.

## Obstacles avant une utilisation hors laboratoire

* L'historique de preuves est volontairement borné, perdu au redémarrage et
  inutilisable sur un parent inconnu ou une autre branche. Dans ces cas,
  modèle coinbase seule et refus des dépenses non prouvées. Pour le généraliser,
  il faut une source de preuves authentifiées, actualisée par bloc, capable de
  restaurer les sorties et les preuves après une réorganisation. Le stump
  compact ne contient pas les données nécessaires pour les générer seul.
* La reconstruction a un coût linéaire et s'exécute dans la boucle réseau.
  Les blocs de pairs ne remplissent pas le cache local. Ajouter des limites
  de temps, un index persistant réversible, des tests de branches concurrentes
  avec dépenses, et une gestion de la resoumission des transactions déconnectées.
* accept_header, connect_block et flush ne forment pas une transaction disque
  unique. Une panne entre ces opérations peut laisser un en-tête en avance
  sur la validation ou un résultat incertain. Vérifier la pointe avant toute
  nouvelle tentative. Il reste à tester les coupures et la récupération.
* Le relais ne conserve qu'un bloc par pair. Pas de rattrapage pour un pair
  retardataire ni de service de preuves Utreexo aux autres nœuds. Tester
  plusieurs pairs, les demandes simultanées et les réorganisations réseau.
* Le RPC de minage ne construit aucun modèle mainnet. Les règles de difficulté,
  déploiements, renouvellement des jobs et politiques de sélection doivent être
  qualifiés séparément. Les capacités des fichiers regtest sont finies.
  Aucun essai physique Bitaxe ou NerdMiner ni essai de charge durable.
