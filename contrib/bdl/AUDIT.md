# Dossier pour un audit indépendant

À remettre à une personne qui n'a pas écrit ce code. Une relecture faite par
l'auteur, humain ou machine, ne compte pas comme audit indépendant.

## Ce qui est en jeu

Le nœud fournit les modèles de blocs et publie les blocs trouvés. Trois
erreurs coûtent de l'argent :

1. un modèle invalide : le bloc trouvé est refusé par le réseau ;
2. un bloc trouvé valide mais refusé ou publié trop tard ;
3. un désaccord avec le réseau : le pool mine sur une chaîne perdante.

Le nœud ne détient ni clé ni portefeuille.

## À lire en priorité

| Fichier, dans `crates/floresta-wire/src/p2p_wire/node/` | Question principale |
| --- | --- |
| `recent_coins/base.rs` | Une pièce fausse, perdue ou en double peut-elle entrer dans la base ? |
| `recent_coins.rs` | La fenêtre reste-t-elle exacte après une réorganisation, un arrêt brutal ou un fichier abîmé ? |
| `tx_pool.rs` | Une transaction invalide peut-elle être choisie ? Un pair peut-il épuiser le processeur ou la mémoire ? |
| `mining.rs`, `check_mined` et `publish_block` | Les scripts ne sont pas revérifiés pour les transactions déjà vérifiées. Est-ce toujours sûr ? |
| `blocks.rs`, `process_block_with_coins` | Un bloc peut-il être connecté avec de mauvaises pièces ? |

Et `chain_state.rs` (`connect_validated`) dans `floresta-chain`, puis
`json_rpc/mining.rs` dans `floresta-node` pour les interrupteurs du mainnet.

## Choix à contester

* L'historique avant l'import n'est pas revérifié : la confiance repose sur
  l'empreinte donnée par le Bitcoin Core qui a produit l'export.
* Si un bloc dépense une pièce inconnue, le nœud s'arrête à ce bloc au lieu de
  le déclarer invalide. Il ne donne alors plus de modèle.
* Une réorganisation plus profonde que la fenêtre (144 blocs au moins) arrête
  le nœud et impose un nouvel import.
* Les transactions sont vérifiées dans la boucle principale du nœud.

## Reproduire les essais

```sh
cargo test --release --locked --workspace --exclude floresta-cli
python3 -EBu contrib/bdl/full_coins.py target/release/florestad --seconds 3600
python3 -EBu contrib/bdl/mining_pool.py target/release/florestad CHEMIN_DE_UTREEXOD
python3 -EBu contrib/bdl/mining_soak.py target/release/florestad CHEMIN_DE_UTREEXOD
```

## Défaut connu

`mining_soak.py --seed 2712`, avec le pont Utreexo : après 58 opérations, une
réorganisation a laissé le nœud bloqué plus de 60 secondes. Cause non établie.
Le mode sans pont n'utilise pas ces preuves.
