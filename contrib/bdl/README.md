# BDL MultiPool et Floresta v0.10.0

## Phase 4

Voir [l’autonomie des preuves et les essais sur signet](PHASE4.md).
Un pair Utreexo reste nécessaire sur un réseau public.

## Phase 3

Voir [la persistance des preuves et les essais regtest](PHASE3.md).
Le minage natif reste verrouillé hors regtest.

## Phase 2

Le [moteur natif regtest](PHASE2.md) ajoute getblocktemplate, submitblock,
la sélection bornée avec preuves et un lanceur BDL indépendant de bitcoind.
Les résultats ci-dessous décrivent le commit historique fe64618.
La décision pour la production reste inchangée.

## Décision de la phase 1

Conserver les deux serveurs Stratum sur bdl-btc.service et le serveur
fusionné également sur bdl-nmc.service. Floresta peut contrôler la chaîne BTC
en parallèle. Cette architecture ajoute une charge et ne libère aucun espace
Core. Une panne de l'observateur ne doit jamais couper une soumission.

Périmètre inspecté : unités utilisateur BTC, sources installées sous
~/.local/lib/bdl-multipool/solo-v3 (pool/bitcoin_solo.py, chains.py,
merged.py, tests et status.py), chemins RPC, mempool, P2P et validation
du dépôt. Les autres chaînes, micrologiciels et démons tiers ne sont pas
certifiés par ces tests.

## Contrat observé

Le client Core.request utilise POST /, JSON sans champ jsonrpc, paramètres
positionnels, id 1 et Basic avec cookie relu à chaque requête.

| Appel | Usage | Décision |
|---|---|---|
| getnetworkinfo | Core.check exige subversion commençant par /Satoshi: | Floresta conserve son identité |
| getblockchaininfo | chain et initialblockdownload au démarrage puis à chaque renouvellement mainnet | contrôle parallèle possible |
| help | détection de createauxblock pour distinguer NMC | absent de Floresta |
| validateaddress | isvalid et scriptPubKey des paiements | champs ajoutés et adresse canonique, sans extensions Core |
| getblocktemplate avec rules segwit | chaque chaîne, cache 2 s | dépend de chaque démon Core |
| submitblock hex | résultat null attendu pour chaque candidat accepté | dépend de chaque démon Core |
| getconnectioncount | status.py avec getblockchaininfo | disponible |
| getrawmempool | hors chemin du pool | liste réelle des txid locaux uniquement, options verbose et mempool_sequence à true refusées |

Les tests emploient en plus des appels d'administration, de portefeuille,
de génération et de lecture des blocs. Ne pas les activer pour le pool.
Les ajouts sont accessibles par HTTP JSON-RPC, sans nouvelle commande CLI.

## Pourquoi conserver Core

* Dans crates/floresta-mempool/src/mempool.rs, accept_to_mempool vérifie
  taille, règles sans contexte et conflits locaux. Cela ne démontre ni
  disponibilité des sorties, ni validité des scripts, maturité ou frais.
  get_block_template assemble un Block interne. Le poids ajouté par les
  ancêtres récursifs demande aussi un contrôle. Il manque la sélection par
  frais et dépendances avec poids et sigops réservés, la construction d'un
  modèle BIP22/23/145 incluant coinbasevalue, version, temps, cible,
  transactions et engagement témoin. Une liste de txid ne suffit pas.
* Dans floresta-wire/src/p2p_wire/node/blocks.rs, connect_block dépend des
  entrées, hachages de suppression et preuves Utreexo. L'accumulateur
  compact seul ne produit pas ces preuves. Un bloc brut soumis par un
  mineur ne les fournit pas. Il faudrait une source de preuves liées au
  parent courant, la reconstruction des entrées intra-bloc, la validation
  complète, une gestion atomique des branches et la diffusion P2P de blocs
  locaux. Le chemin de relais de transactions ne remplit pas ce rôle.
  Aucun connect_block, paramètre de consensus ou mécanisme Utreexo modifié.
* Lors d'une réorganisation, chain_state.rs gère le retour de l'accumulateur.
  Il faudrait aussi invalider les modèles et les preuves, réexaminer les
  transactions déconnectées et tester la propagation entre pairs. Core
  reste responsable de ces opérations pour BTC. Les méthodes minières
  absentes renvoient une erreur. Aucun relais ne traduit une erreur en succès.
* Job conserve transactions, frais et engagement témoin du modèle, construit
  les deux paiements et insère dans la coinbase BTC l'engagement d'un seul
  enfant Namecoin. Le serveur vérifie l'identifiant 1, assemble l'AuxPoW,
  compare les deux cibles et soumet séparément les candidats éligibles.
  createauxblock et submitauxblock ne sont pas appelés. Une share acceptée
  ne prouve pas l'acceptation des deux blocs. Vérifier les deux journaux.
* Stratum V1 conserve subscribe, configure (masque 1fffe000), authorize,
  set_difficulty, notify et submit, extranonce2 de 4 octets. Les changements
  de parent BTC ou NMC purgent les anciens jobs au renouvellement. Valider
  séparément sur Bitaxe et NerdMiner le format adresseBTC[+adresseNMC].worker,
  le version rolling, la difficulté minimale, les reconnexions, doublons et
  jobs périmés. Aucun essai physique effectué.

## Reproduction depuis la racine du dépôt (Fish)

Sur cette machine limiter les compilations à un travail à la fois.

```fish
set -lx CARGO_BUILD_JOBS 1
cargo build --locked --release -p florestad
cargo build --locked --release -p floresta-cli
cargo fmt --all -- --check
cargo clippy --locked -p floresta-node -p floresta-wire -p floresta-rpc --lib -- -D warnings
cargo test --locked -p floresta-node -p floresta-chain --lib
cargo test --locked -p floresta-node -p floresta-chain --lib -- --ignored test_validate_many_inputs_block
python3 -EBu contrib/bdl/regtest.py target/release/florestad
```

Le test exige bitcoind, le répertoire solo-v3 et coins-v1/nmc/namecoind.
Tous les démons de test utilisent des répertoires temporaires et la boucle
locale. --baseline désactive uniquement les contrôles des nouvelles RPC
pour tester le binaire d'origine. Deux nœuds Core construisent des branches concurrentes. Le contrôle
détecte leur divergence avant connexion, puis vérifie la convergence après
diffusion P2P et le retrait de l'ancien bloc de la chaîne active.
Le test Stratum négocie le version rolling, rejette des bits hors masque
et vérifie la version et le nonce acceptés par Core.
L'observateur isolé reste au genesis en IBD. Il faudrait aussi un pair
Utreexo de test pour comparer les états validés après réorganisation.

## Installation facultative après validation, sans bascule

Vérifier la disponibilité de 38332 et la marge mémoire avant toute activation.
Le cookie de Core doit exister dans ~/bitcoin-mainnet/.cookie et le RPC
Core écouter en local sur 8332. Ne copier aucun cookie. Le nouveau service
utilise son propre cookie dans le répertoire privé de runtime. Ne pas
réutiliser une configuration Floresta préexistante. Les unités ci-dessous
sont des modèles et ne sont pas activées par la compilation.

```fish
set dest ~/.local/lib/bdl-floresta
install -d -m 700 $dest
install -m 700 target/release/florestad contrib/bdl/check.py $dest/
install -m 644 contrib/bdl/bdl-floresta* ~/.config/systemd/user/
systemd-analyze --user verify ~/.config/systemd/user/bdl-floresta*
systemctl --user daemon-reload
systemctl --user start bdl-floresta.service
systemctl --user start bdl-floresta-check.timer
systemctl --user show bdl-floresta.service -p CPUUsageNSec -p MemoryCurrent -p MemoryPeak -p IOReadBytes -p IOWriteBytes
du -sh ~/.local/state/bdl-floresta
journalctl --user -u bdl-floresta-check.service -n 20
```

Le contrôle toutes les cinq minutes échoue pendant l'IBD, sans pair,
sans cookie ou si les hauteurs et hachages divergent. Une nouvelle pointe
pendant la lecture peut déclencher une alerte transitoire. Examiner toute
divergence persistante. Aucun redémarrage de Core ou du pool. Les limites
cgroup proposées nécessitent une délégation effective. Contrôler aussi les
shares périmées, la pression mémoire et les écritures Btrfs pendant l'IBD.
Les filtres et Electrum sont désactivés, les validations conservées.
Aucune modification de LUKS, Btrfs, ZRAM ou des services existants.

## Retour arrière

```fish
systemctl --user disable --now bdl-floresta-check.timer
systemctl --user stop bdl-floresta-check.service
systemctl --user disable --now bdl-floresta.service
systemctl --user is-active bdl-btc.service bdl-nmc.service bdl-btc-solo.service bdl-btc-nmc-solo.service
```

Les pools restent sur leurs points d'accès initiaux. Conserver les données.

## Résultats locaux du 27 décembre 2026

* Les builds release séparés de florestad et floresta-cli ainsi que
  cargo fmt --all -- --check ont réussi. Le démon testé affiche
  v0.10.0-dirty car compilé avant le commit local.
* Clippy a réussi avec -D warnings sur les bibliothèques floresta-node,
  floresta-wire et floresta-rpc.
* 193 tests de floresta-chain et 41 de floresta-node ont réussi.
  Le test test_validate_many_inputs_block ignoré par défaut en debug
  a également réussi en exécution séparée. Ces tests couvrent notamment
  la restauration de l'accumulateur lors des réorganisations.
* Le scénario regtest.py a vérifié le refus HTTP 401 sans authentification,
  le même script de paiement que Core, une adresse invalide, le mempool vide
  puis le txid d'une transaction signée par le portefeuille Core, l'erreur
  -32602 en mode verbose et -32601 pour les deux méthodes de minage.
  Le relais local de cette transaction à la hauteur 0 illustre pourquoi
  la présence dans le mempool ne garantit pas la dépensabilité.
* Sur Core, le bloc à coinbase modifiée a été rejeté avec bad-txnmrklroot.
  Réorganisation P2P, version rolling, jobs périmés et paiements vérifiés.
  Pour le test solo avec trois transactions, 4 900 004 802 sat au mineur
  et 100 000 098 sat au pool, soit 4 900 sat de frais au-delà de la
  subvention. Sur les démons BTC et NMC, les deux blocs ont été acceptés
  et les sorties vérifiées. Namecoin a aussi accepté un bloc auxiliaire seul.
* Floresta modifié sans pair à la hauteur 0, IBD active, a montré une RSS
  de 1 250 748 Kio, un pic de 1 791 284 Kio et 1 270 509 568 octets
  alloués dans le répertoire temporaire. Sur cinq secondes au repos,
  aucun tick CPU supplémentaire observé. Ces valeurs incluent des fichiers
  mappés et varient avec la pression mémoire. Elles ne mesurent ni l'usure
  SSD ni le débit en synchronisation. Ne pas en déduire une économie mainnet.
* systemd-analyze --user verify a réussi avec substitution temporaire du
  chemin de l'exécutable par celui du dépôt. Le service n'a pas été installé
  ni démarré. Les limites cgroup restent à évaluer en situation réelle.
  Au contrôle en lecture seule, les trois unités BTC étaient inactives,
  bdl-nmc.service était actif. Aucun changement de leur état demandé.
