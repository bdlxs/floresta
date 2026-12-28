# Phase 5 : modèles avec transactions et envoi des blocs

Le nœud reçoit les transactions du réseau, les vérifie, remplit ses modèles et
publie les blocs trouvés. Tout est désactivé par défaut.

| Variable | Effet |
| --- | --- |
| `FLORESTA_RECENT_BLOCKS=144` | Garde les pièces créées par les 144 derniers blocs et demande les transactions aux pairs. De 1 à 1 008, 0 ou absente pour désactiver. |
| `FLORESTA_COIN_SNAPSHOT`, `FLORESTA_COIN_HEIGHT`, `FLORESTA_COIN_HASH` | Premier démarrage du mode sans preuve : fichier de `dumptxoutset`, sa hauteur et son `txoutset_hash`. |
| `FLORESTA_COIN_CHECK=1` | Écrit au démarrage l'empreinte de toutes les pièces, à comparer à `gettxoutsetinfo` de Core. |
| `FLORESTA_TEMPLATE_DRY_RUN=1` | Ouvre `getblocktemplate` sur le mainnet, sans envoi possible. |
| `FLORESTA_MAINNET_MINING=1` | Ouvre aussi `submitblock` sur le mainnet. |

## Principe

Un bloc miné circule sans preuve Utreexo. Pour miner une transaction, il
suffit de savoir que ses pièces existent et ne sont pas dépensées. C'est
certain pour une pièce créée dans un bloc que le nœud a validé, tant qu'aucun
bloc suivant ne la dépense. Les transactions qui utilisent une pièce plus
ancienne que la fenêtre sont écartées.

* `recent_coins.rs` : les pièces de la fenêtre, reconstruites au démarrage
  depuis les blocs gardés sur disque et vérifiés par leur hash.
* `tx_pool.rs` : chaque transaction demandée est entièrement vérifiée une fois,
  scripts compris. Remplacement par des frais plus élevés, 25 ancêtres au plus,
  64 Mo au plus. Une réorganisation remet en jeu les transactions des blocs
  abandonnés.
* `mining.rs`, `publish_block` : contrôle complet du bloc, annonce à tous les
  pairs, puis demande de preuve pour le connecter localement. Les scripts ne
  sont pas revérifiés si toutes les transactions l'ont déjà été, témoin compris.
* `gettxpoolstatus` : état de la fenêtre et de la réserve.

## Mode sans preuve Utreexo

Avec toutes les pièces non dépensées sur disque, le nœud valide les blocs
sans aucun pair Utreexo et peut miner les transactions anciennes.

* `recent_coins/base.rs` : la base, importée une fois depuis Bitcoin Core et
  refusée si son empreinte diffère. Elle n'avance que par blocs entiers, dans
  une seule transaction disque.
* Les blocs récents (144 à 180 en temps normal) restent en mémoire. Une réorganisation ne
  touche donc pas la base.
* L'accumulateur Utreexo n'est plus suivi : ce répertoire de données ne peut
  pas revenir au mode avec preuves.

Import du 27 décembre 2026 : 161 002 060 pièces au bloc 980 896, 2 min 30,
13 Go, empreinte identique à celle de Core.

## Frais mesurés

Sur 1 681 blocs du mainnet (976 680 à 978 360), les frais font 0,68 % du
revenu. Sans la base, une fenêtre de 144 blocs en récupère 61 %, une de 1 008
blocs 74 %.

## Pool Bitcoin

`solo_pool.py` sert les mineurs en solo, sur la boucle locale : Bitcoin sur
Floresta, et DGB, PPC, BCH ou XEC sur leur nœud officiel. Avec un nœud
Namecoin, `ADRESSE_BTC+ADRESSE_NMC.nom` mine les deux chaînes à la fois ; si
Namecoin s'arrête, Bitcoin continue. Un bloc trouvé est écrit sur disque
avant son envoi. Le dossier `pool` contient le code des blocs, repris de
https://github.com/bdlxs/bdlxs. Les chiffres publics sont sur `/api/v1/miningboard/CODE`.

`solo_pool_test.py` (BTC et NMC) et `solo_pool_coins_test.py` (les autres) le
vérifient en regtest : les nœuds officiels acceptent les blocs, et la
récompense est partagée à 98 % et 2 %. Ces bancs attendent les démons de chaque
monnaie dans `~/.local/lib/bdl-multipool`.

## Partage des blocs

`--scheme` choisit qui un bloc paie. La pool ne garde jamais l'argent des
mineurs : le bloc paie directement chacun, et 2 % à la pool.

| Mode | Partage |
| --- | --- |
| `SOLO` | Tout au mineur qui trouve le bloc. Par défaut. |
| `PPLNS` | Selon les dernières parts, pour deux blocs de travail. |
| `PROP` | Selon les parts depuis le dernier bloc de la pool. Si ce bloc est remplacé par un autre, ses parts comptent à nouveau. |

Un bloc paie une vingtaine de mineurs au plus, les plus gros d'abord. En
`PROP`, les parts des autres restent comptées pour le bloc suivant. Les parts sont écrites
sur disque toutes les 5 secondes. `/api/v1/shares/ADRESSE` donne la part d'un
mineur. BXL fonctionne aussi, avec `--coin BXL` et sans cookie. Le minage
fusionné avec Namecoin reste en solo.

`sharing_test.py` vérifie les calculs, et `sharing_pool_test.py` les paiements
sur un nœud BDLXS en regtest, redémarrage de la pool compris.

## Vérifications

```sh
python3 -EBu contrib/bdl/mining_pool.py target/release/florestad CHEMIN_DE_UTREEXOD
python3 -EBu contrib/bdl/mining_soak.py target/release/florestad CHEMIN_DE_UTREEXOD --seconds 7200
python3 -EBu contrib/bdl/full_coins.py target/release/florestad --seconds 3600
python3 -EB contrib/bdl/mainnet_fees.py PORT COOKIE REPERTOIRE 12
```

Le premier compare les modèles à ceux de Core, soumet huit blocs faux, publie
des blocs reçus par Core en P2P seulement, puis réorganise et redémarre. Le
deuxième tire des opérations au hasard et fait valider chaque modèle par Core.
Le troisième fait de même sans pont, avec des arrêts brutaux, et compare
l'empreinte des pièces à celle de Core. Le dernier compare les frais des
modèles à ceux des blocs réels du mainnet. `miner_trial.py` sert des
modèles à blanc à de vrais mineurs, et `miner_probe.py` le vérifie avec un
petit mineur logiciel. Un Bitaxe y a miné 54 minutes le 28 décembre 2026 :
435 parts acceptées, aucune refusée.

## Limites

* Hors du mode sans preuve, un nouveau bloc n'est validé qu'avec une preuve
  venue d'un pont Utreexo, y compris un bloc trouvé par nos soins.
* Un blocage après réorganisation a été vu une fois avec le pont, voir
  `AUDIT.md`. L'endurance d'une heure du mode sans pont a été interrompue.
* Un bloc valide contenant une pièce hors de la fenêtre est refusé. Cela ne
  concerne pas les blocs issus de nos modèles.
* Aucune personne indépendante n'a audité ce code, et la pool n'a pas encore
  trouvé de bloc sur le mainnet.
