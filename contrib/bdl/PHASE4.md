# Phase 4 : autonomie des preuves et réseau public de test

Base `77e5229`, branche `bdl/floresta-hybrid`. Le minage natif reste réservé à regtest. Signet sert à l’observation. Aucun déploiement, changement de service ou accès aux bases de production. Conserver Bitcoin Core pour les pools de production.

## Conclusion

Le mécanisme est correct mais l’autonomie n’est pas atteinte sur un réseau public. Floresta connecte un bloc sans pair Utreexo lorsque toutes ses entrées sont suivies localement. C’est le cas sur le banc regtest. Sur signet, sur 286 blocs non vides, aucun n’est entièrement prouvable avec 2 048 pièces et 2 le sont avec 16 384. Le nœud y dépend toujours d’un pair Utreexo pour valider la chaîne. Le suivi local reste utile à la sélection de transactions pour un modèle de bloc.

## Fonctionnement

- Un bloc reçu sans preuve est d’abord confronté aux pièces suivies. Si toutes les entrées sont prouvables, la preuve locale passe par la même validation que celle d’un pair. Sinon le nœud demande une preuve à un pair Utreexo, ou attend.
- Si la validation échoue avec une preuve locale, aucun pair n’est pénalisé. Les pièces suivies sont abandonnées et un pair Utreexo tranche.
- Regtest conserve les premières pièces vues. Signet et testnet4 conservent une fenêtre glissante des pièces les plus récentes. Les scripts surveillés sont évincés en dernier.
- Sur ces réseaux publics, le suivi commence à 288 blocs de la meilleure pointe connue. Mainnet et testnet3 ne sont pas suivis.
- Après une réorganisation, le point de reprise de la bifurcation est restauré avant toute preuve locale.

| Variable | Regtest | Signet et testnet4 |
| --- | --- | --- |
| FLORESTA_PROOF_COINS | 128, de 2 à 2 048 | 2 048, de 2 à 16 384 |
| FLORESTA_PROOF_DEPTH | 64, de 2 à 2 048 | identique |
| FLORESTA_PROOF_SCRIPTS | sans effet | scriptPubKey en hexadécimal, séparés par des virgules |
| FLORESTA_PROOF_SHADOW=1 | rejoue les transactions prouvables dans la sélection minière | identique |

La RPC `getutreexoproofstatus` donne l’état du suivi et les compteurs depuis le démarrage. `contrib/bdl/signet.py` en affiche la synthèse en lecture seule. `bdl-floresta-signet.service` est un modèle non installé.

## Défauts du suivi P2P corrigés

Les deux premiers existaient dans Floresta v0.10.0 et concernent aussi un nœud disposant de pairs Utreexo.

1. Un bloc annoncé pendant la synchronisation initiale était ignoré. Le nœud gardait un retard jusqu’à l’annonce suivante ou au contrôle de pointe périmée. Il redemande les en-têtes à la fin de la synchronisation.
2. Une annonce reçue moins de 30 secondes après la précédente du même pair était ignorée. Le nœud accepte désormais 10 messages d’inventaire par pair et par fenêtre de 30 secondes. Cette limite reste une protection contre l’abus, plus souple que l’originale.
3. Défaut de cette phase, trouvé par le banc : après une réorganisation, les pièces suivies restaient sur l’ancienne branche et le nœud sans pair Utreexo restait bloqué.

## Reproduction depuis la racine du dépôt

Les commandes de la phase 3 restent valables. S’y ajoutent :

```sh
python3 -EBu contrib/bdl/autonomy.py target/release/florestad
python3 -EB contrib/bdl/signet.py CHEMIN_DU_COOKIE --port 38432
```

## Résultats du 27 décembre 2026

Formatage, Clippy avec avertissements bloquants et compilation release réussis. 194 tests chaîne, 41 nœud, 10 mempool et 31 tests réseau ciblés réussis. 110 tests réseau hors filtre. Cinq nouveaux tests comparent les pièces suivies à une forêt Utreexo complète qui ne partage pas leur code de mise à jour.

### Regtest sans pair Utreexo

Core est le seul pair. Aucun appel à submitblock.

- 8 blocs avec dépenses, 92 transactions et 143 entrées, tous connectés par preuve locale.
- Reprise après redémarrage avec la même pointe et les mêmes racines, puis nouvelle dépense.
- Réorganisation P2P de 3 blocs, puis nouvelle dépense. Aucun échec de preuve locale.
- Avec 2 pièces suivies, un bloc non prouvable reste non validé et le pair reste connecté.

Les bancs des phases 2 et 3 réussissent sur le même binaire. `regtest.py` a échoué une première fois avant de lancer Namecoin, car le lanceur du pool utilise le port voisin du port réservé sans vérifier qu’il est libre. Second passage réussi. Endurance de 10 000 blocs en 168,84 s, pic RSS de 52 708 Kio, submitblock médiane 7,489 ms et p95 12,261 ms.

### Signet public

Nœud observateur limité à 60 % d’un cœur et 900 Mio, répertoire neuf par essai, reprise à la hauteur 331 881 fournie par assume-utreexo. L’historique antérieur n’est pas revalidé. Même binaire que les bancs, une fenêtre par essai, compteurs relevés à l’arrivée à la pointe. Les deux plages de 288 blocs diffèrent d’un ou deux blocs.

| Mesure | 2 048 pièces | 16 384 pièces |
| --- | ---: | ---: |
| Pointe à l’arrivée | 336 976 | 336 977 |
| Blocs suivis, dont vides | 288, dont 2 | 288, dont 2 |
| Blocs entièrement prouvables | 0 sur 286 | 2 sur 286 |
| Blocs connectés par preuve locale | 0 | 0 |
| Transactions prouvables | 10 819 sur 48 057, 22,5 % | 27 633 sur 48 206, 57,3 % |
| Entrées prouvables | 15 739 sur 106 967, 14,7 % | 73 490 sur 107 476, 68,4 % |
| Plus ancienne pièce suivie, écart à la pointe | 7 blocs | 76 blocs |
| Durée moyenne par bloc suivi | 0,75 s | 2,29 s |
| Pic mémoire du cgroup | 222 543 872 octets | 313 208 832 octets |
| Allocation du répertoire | 78 462 976 octets | 190 390 272 octets |
| Temps depuis le lancement | environ 14 min | environ 20 min |

Avant le suivi, le premier essai connecte 4 806 blocs en 597 s, soit 0,12 s par bloc. Les durées incluent l’attente réseau, la sélection d’essai et la limite de processeur. Le second essai partageait la machine avec le premier nœud. Ne pas en déduire une latence de minage.

Les 2 blocs prouvables du second essai ont été connectés avec la preuve d’un pair. Pendant le rattrapage, les blocs arrivent avant la connexion de leur parent et la preuve est demandée aussitôt. La connexion locale n’a donc pas été observée sur un réseau public.

Une réorganisation réelle d’un bloc a eu lieu pendant l’observation. Le premier nœud a remplacé le bloc 336 976 puis connecté 336 977 deux secondes plus tard, et 336 978 ensuite. Les trois hash sont identiques à ceux d’un explorateur public. Le second nœud est resté 2 minutes 12 secondes sur 336 977 après son arrivée, car un pair n’a pas répondu et aucun pair Utreexo de remplacement n’était connecté. Il a changé de pair après le délai de 2 minutes puis validé 336 978. L’observation en direct a duré environ 25 minutes et ne constitue pas un essai d’endurance.

Les transactions prouvables ont toutes passé la sélection minière, scripts compris. Aucun échec de preuve locale.

## Pont local avec la forêt complète

`utreexod` 0.6.0 valide la chaîne depuis le bloc de genèse, conserve la forêt Utreexo entière et sert les preuves à Floresta. L’archive officielle correspond à l’empreinte de son manifeste, publié sans signature. `bdl-utreexod-signet.service` le lance sans accès au dossier personnel, en écoute locale seulement et sans RPC.

- Désactiver l’élagage. Lorsqu’il est actif, cette version ignore les demandes de preuve des 288 derniers blocs, par une comparaison inversée dans `server.go`.
- Sur regtest seulement, cette version efface ses blocs à chaque démarrage mais garde la forêt, qui devient fausse. Le banc repart d’un répertoire vide. Floresta a rejeté les preuves invalides produites dans ce cas. Signet n’est pas concerné : après un arrêt propre à la hauteur 28 616, le pont reprend au même bloc. La validité des preuves produites ensuite reste à vérifier par Floresta à la pointe.
- Un pont ignore sans réponse les demandes reçues avant qu’il ait le bloc. Floresta redemande la preuve dès que le pont annonce le bloc, et toutes les 10 secondes à un pair configuré à la main. Les autres pairs gardent le délai de 2 minutes.

```sh
python3 -EBu contrib/bdl/bridge.py target/release/florestad CHEMIN_DE_UTREEXOD
```

Banc réussi le 27 décembre 2026 : quatre blocs dépensant des pièces non suivies, tous prouvés par le pont, réorganisation P2P de 3 blocs, bloc laissé en attente sans le pont, puis validé 16,0 s après l’arrivée d’un nouveau pont. 33 tests réseau ciblés réussis.

## Limites et suite

- Les entrées anciennes imposent un pair Utreexo pour presque tous les blocs publics. Agrandir la fenêtre améliore la sélection de transactions, pas l’autonomie de validation. Pour se passer de pairs tiers, il faut un nœud local qui conserve la forêt complète et serve les preuves.
- Peu de pairs Utreexo publics sont disponibles sur signet. L’un des deux noms DNS consultés n’a renvoyé aucune adresse.
- La sélection sur signet est une simulation à partir de transactions déjà confirmées. Elle ne mesure ni un mempool public, ni la qualité des frais d’un modèle.
- Signet ne peut pas être miné sans la clé du défi. Testnet4 est accepté par le suivi mais n’a pas été essayé.
- Mainnet garde les fichiers mappés d’origine, avec une somme de contrôle de l’ensemble à chaque bloc. Le coût est à mesurer avant l’observation parallèle.
- Restent à faire : essais physiques Bitaxe, NerdMiner et BDLMiner, observation mainnet en parallèle de Core, audit par une personne indépendante et endurance longue. Le remplacement de Core reste bloqué.
