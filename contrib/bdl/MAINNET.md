# Floresta sur le mainnet, sans Bitcoin Core

Observation et modèles de blocs à blanc. `submitblock` reste refusé hors
regtest et aucun mineur n'est relié à ce nœud.

## Démarrage

Le nœud part du point Utreexo inscrit dans le code (bloc 976 679) et vérifie
tous les blocs suivants. Ce point et les blocs antérieurs ne sont pas
revérifiés.

```fish
env FLORESTA_TEMPLATE_DRY_RUN=1 target/release/florestad --network bitcoin \
    --data-dir ~/.local/state/bdl-floresta-mainnet \
    --rpc-address 127.0.0.1:38332 \
    --rpc-cookie-file $XDG_RUNTIME_DIR/bdl-floresta-mainnet/cookie \
    --no-cfilters --disable-electrum --no-log-file --no-backfill
```

`FLORESTA_TEMPLATE_DRY_RUN=1` ouvre `getblocktemplate` sur le mainnet. Chaque
modèle porte `"dryrun": true`.

## Comparaison avec les blocs réels

```fish
python3 -EB contrib/bdl/mainnet_dry.py 38332 $XDG_RUNTIME_DIR/bdl-floresta-mainnet/cookie 6
```

Le script recalcule la cible, la récompense et l'engagement témoin, puis
vérifie que l'en-tête réellement miné sur le même parent respecte la
difficulté et l'heure minimale du modèle. Il contrôle aussi que `submitblock`
est refusé.

## Corrections apportées

* La difficulté du modèle était celle du bloc précédent, donc fausse tous les
  2 016 blocs. Elle vient maintenant du calcul utilisé pour valider les blocs.
* Au démarrage, un pair en retard ou muet pouvait bloquer indéfiniment la
  recherche de la meilleure chaîne. Un pair en retard est désormais interrogé
  jusqu'à sa propre pointe, et un pair muet est remplacé après 60 secondes.

## Limites

* Modèles sans transactions : seule la récompense de base est comptée.
* Les preuves des nouveaux blocs viennent de ponts Utreexo publics.
* La soumission de blocs sur le mainnet n'est pas écrite.
