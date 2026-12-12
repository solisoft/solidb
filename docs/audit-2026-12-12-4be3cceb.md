# Audit transversal de SoliDB — 12 décembre 2026

**Révision examinée `4be3cceb`. Je recommande de bloquer la publication de cette révision jusqu’à correction des trois P0.** Deux transactions sérialisables peuvent violer une règle métier, un rafraîchissement peut bloquer la réplication d’autres collections et une sauvegarde réussie peut omettre une collection entière.

Ce rapport complète [l’audit de la révision bd45b6f8](audit-2026-12-12.md). Tous les essais ont utilisé des données jetables. Aucune conclusion sur les données de production. Les références aux lignes correspondent à la révision examinée.

## P0 — Bloquants reproduits

### 01 · Le curseur HTTP ne garantit pas l’isolation sérialisable

[Branche transactionnelle du curseur](../src/server/handlers/query.rs#L570) · [API dédiée](../src/server/transaction_handlers.rs#L449) · [Client HTTP Rust](../clients/rust-client/src/client/http_client.rs#L350)

Deux documents `a` et `b` portent chacun `active:true`. Il doit toujours rester au moins un document actif.

1. Ouvrir deux transactions A et B avec `isolationLevel: "serializable"`.
2. Par `POST /_api/database/{db}/cursor` et `X-Transaction-ID`, A lit le statut de b, B celui de a. Les deux lisent vrai.
3. A désactive a et B désactive b, puis valider A et B dans cet ordre.
4. Refaire sur des données neuves via `/transaction/{id}/query`.

| Chemin | Commit A | Commit B | Documents encore actifs |
|---|---|---|---|
| Curseur avec en-tête | 200 | 200 | Aucun |
| Requête transactionnelle dédiée | 200 | 409 | b |

Le premier chemin crée un exécuteur sans contexte transactionnel pour les lectures. Autre reproduction avec le même en-tête, une insertion annoncée comme préparée reste invisible à la lecture suivante. Le client Rust HTTP utilise ce chemin.

**Correction attendue** — Partager le moteur transactionnel de l’API dédiée, y compris suivi des lectures et superposition des écritures. Conserver les contrats de réponse propres aux deux routes. Ajouter les deux scénarios à chaque route et au client Rust. D’ici là, employer la route dédiée pour les requêtes transactionnelles.

### 02 · Rafraîchir une vue peut bloquer la réplication des écritures suivantes

[Création](../crates/solidb-sdbql/src/sdbql/executor/materialized_views.rs#L138) · [Rafraîchissement](../crates/solidb-sdbql/src/sdbql/executor/materialized_views.rs#L216) · [Application sur le pair](../crates/solidb-cluster/src/sync/worker.rs#L1420)

Sur deux nœuds locaux après élection, créer `src` et `inventory`, vérifier les deux copies, puis exécuter `CREATE MATERIALIZED VIEW summary AS FOR d IN src RETURN d`. Le premier nœud voit la vue, le second renvoie 404 pour le résultat et le catalogue. Le rafraîchissement réussit sur le premier, mais le second réessaie d’appliquer `TruncateCollection` sur une collection absente. Une insertion dans `inventory` juste après reçoit 200 et reste introuvable sur le pair pendant les neuf secondes de vérification. Reproduit à nouveau avec le binaire recompilé. La durée au-delà de cette fenêtre reste inconnue.

La création locale ne publie pas les opérations nécessaires au pair, contrairement au rafraîchissement. **Critère de sortie** — Tester création, lecture, rafraîchissement, suppression et redémarrage sur deux nœuds, puis la réplication d’une écriture indépendante. Prévoir une réparation pour les journaux déjà bloqués. Ne pas ignorer silencieusement l’opération en erreur. En attendant, éviter les rafraîchissements en cluster.

### 03 · Une collection ordinaire nommée `events_s1` est absente des répliques et du dump

[Détection par suffixe](../crates/solidb-types/src/shard.rs#L376) · [Liste HTTP](../src/server/handlers/collections/read.rs#L82) · [Réplication](../crates/solidb-cluster/src/sync/worker.rs#L1037) · [Export](../src/bin/solidb-dump.rs#L430)

Créer sans partitionnement `events_s1` et `events_s01`, puis y écrire un document. Les deux créations et écritures réussissent. Seul le second nom apparaît sur le pair, avant toute opération sur les vues. Sur une instance indépendante, insérer cinq lignes dans `events_s1`, exporter la base, restaurer ailleurs. Les deux outils sortent avec le code 0, mais la lecture dans la copie renvoie 404.

La correction précédente du cas `order_sales2026` laisse les suffixes numériques canoniques ambigus. **Correction attendue** — Identifier les partitions par leur appartenance au catalogue. Si les noms sont réservés, les refuser à la création et prendre en charge les collections existantes. Vérifier la parité entre inventaire physique, API, export et réplication. Contrôler les sauvegardes déjà produites avant de s’y fier.

## P1 — Corrections prioritaires

### 04 · Des mutations transactionnelles échouent sans erreur — reproduit

[Interprétation manuelle](../src/server/handlers/query.rs#L750) · [Cas ignorés](../src/server/handlers/query.rs#L844)

Sur une ligne de clé `5` et de valeur `n:5`, exécuter avec la même configuration que pour le constat 01.

```sdbql
UPSERT {_key:"5"} INSERT {_key:"5", n:55} UPDATE {n:55} IN orders
```

Le curseur répond 200, zéro mutation et un commit réussi. La valeur reste 5. La route transactionnelle dédiée annonce une mutation, relit 55 avant validation et conserve 55 ensuite. Par ailleurs, un filtre `d.n > @v` sans valeur liée devant un `REMOVE` reçoit 200 et zéro mutation dans le curseur transactionnel, contre 400 hors transaction. Le filtre convertit l’erreur en faux. Propager les erreurs et refuser explicitement chaque clause non prise en charge jusqu’à unification des exécuteurs.

### 05 · Une création refusée laisse une collection sans contrainte — reproduit

[Création HTTP](../src/server/handlers/collections/lifecycle.rs#L123) · [Compilation du schéma](../crates/solidb-storage/src/storage/collection/schema.rs#L143)

Avec `validationMode:"strict"` et `schema:{"type":"not-a-type"}`, la création renvoie 400. La lecture du schéma renvoie ensuite 200, schéma nul et mode désactivé. Une nouvelle création corrigée échoue en 409. Un document peut être inséré. Autre cas, le mode mal orthographié `strcit` renvoie 200, désactive la validation et accepte une ligne sans le champ obligatoire. Le témoin en mode strict la refuse.

Valider le mode et compiler le schéma avant publication. Une requête rejetée doit laisser le nom disponible et aucune collection résiduelle.

### 06 · Le catalogue des graphes empêche une restauration complète — reproduit

[Export des collections](../src/bin/solidb-dump.rs#L449) · [Catalogues gérés](../crates/solidb-storage/src/storage/protected.rs#L62)

Un premier aller-retour des collections `customers` et `follows` réussit. Ajouter `RETURN CREATE_GRAPH("social",{vertices:["customers"],edges:["follows"]})`, puis refaire l’opération. Le dump réussit, la restauration échoue sur un lot en 403. `GRAPH_INFO("social")` fonctionne dans la source et renvoie « unknown graph » dans la copie. Les autres données ont déjà été partiellement chargées.

Exporter une définition de graphe typée et la recréer par l’API de catalogue après les collections. Tester aussi les graphes vides et les relances avec remplacement.

### 07 · Une restauration réussie change trois propriétés persistantes — reproduit

[Collections](../src/bin/solidb-dump.rs#L790) · [Colonnes](../src/bin/solidb-dump.rs#L648) · [Index](../src/bin/solidb-dump.rs#L1132) · [Reconstruction](../src/bin/solidb-restore.rs#L1352)

| Propriété vérifiée après un aller-retour logique | Source | Copie |
|---|---|---|
| Versionnage des documents | activé | désactivé |
| Rétention colonnaire | 86 400 secondes | aucune |
| Index persistant incluant les valeurs absentes | `sparse:false`, 1 document indexé | `sparse:true`, 0 document indexé |

Les trois cas ont donné un code de sortie 0. Le premier concerne aussi les futures écritures, indépendamment de la conservation des anciennes versions. L’index testé était non unique. Conserver les propriétés dans les déclarations, préciser les limites historiques du format et comparer les métadonnées après restauration.

### 08 · Les vues avec paramètres ne peuvent pas être reconstruites seules — reproduit

[Définition](../crates/solidb-sdbql/src/sdbql/executor/materialized_views.rs#L106) · [Reconstruction](../src/bin/solidb-restore.rs#L997)

`CREATE MATERIALIZED VIEW filtered AS FOR d IN src FILTER d.n > @v RETURN d` avec `v=3` réussit. Un rafraîchissement sans paramètre échoue en 400. L’export se termine avec succès et la restauration dans une base neuve échoue en 400. Le texte et l’arbre sont stockés sans les valeurs liées. Refuser les définitions non autonomes dès la création, ou définir un mécanisme explicite de paramètres persistants. Ne pas sauvegarder implicitement des paramètres potentiellement confidentiels.

### 09 · Des écritures directes acceptées dans une vue disparaissent à la restauration — reproduit

[Collection dérivée omise](../src/bin/solidb-dump.rs#L464) · [Remplacement des lignes](../crates/solidb-sdbql/src/sdbql/executor/materialized_views.rs#L213)

Une vue de cinq lignes accepte par l’API document une sixième ligne de clé `manual` en HTTP 200. Sans rafraîchissement, le dump et la restauration réussissent. La copie contient seulement les cinq lignes recalculées. Le recalcul est cohérent avec une vue dérivée. L’acceptation d’écritures ordinaires rend leur durée de vie ambiguë. Refuser ces écritures, y compris depuis les autres chemins de mutation, ou définir et tester leur conservation.

### 10 · Un refus explicite d’auto-indexation à la création est oublié — reproduit

[Création](../src/server/handlers/collections/lifecycle.rs#L152) · [Modification](../src/server/handlers/collections/properties.rs#L101) · [Construction](../crates/solidb-storage/src/storage/collection/indexes.rs#L271)

Sur une base autorisée, budget de 12 Mio et seuil de test de 1 ms, créer `orders` avec `autoIndex:false`. Après sept lectures administrateur hors cache sur 30 000 lignes, le rapport indique 2 588 124 octets dépensés pour un index automatique. La liste affiche toujours `autoIndex:false`. La création ne traite que la valeur vraie. La modification des propriétés écrit aussi le refus, que la construction sait lire. Conserver les trois états « omis », « vrai » et « faux » et tester leur persistance après restauration.

### 11 · La synchronisation avance avant accusé de réception — comportement reproduit, risque conditionnel

[Lecture et avancement](../src/server/handlers/sync.rs#L430) · [Accusé](../src/server/handlers/sync.rs#L873)

Après ouverture d’une session et insertion d’un document, deux appels de lecture identiques sans accusé donnent une modification puis zéro. Le serveur lit le vecteur client sans l’utiliser pour reprendre et avance la séquence avant la confirmation. Si la réponse se perd, un nouvel appel de la même session ne rejoue pas le lot. La perte d’un paquet n’a pas été provoquée. Définir la garantie de livraison, séparer position envoyée et position confirmée, puis tester une interruption avant accusé et la reprise avec filtres.

### 12 · Un pair WebSocket peut cesser de transmettre sans signal au client — lecture du code

[Émission des retards](../src/server/handlers/websocket.rs#L743) · [Décodage sur le pair](../crates/solidb-cluster/src/cluster/websocket_client.rs#L80) · [Transfert](../src/server/handlers/websocket.rs#L769)

Le pair ne transmet que les messages décodables comme `ChangeEvent`. La notification `lagged` et les erreurs de contrôle sont ignorées. La tâche de transfert quitte aussi la boucle après déconnexion, tandis que les autres sources peuvent garder l’abonnement ouvert. Tester une interruption d’un seul pair avec un autre flux encore actif. Propager un avis de resynchronisation ou rétablir l’abonnement avec reprise vérifiable.

## P2 — Fiabilité, coûts et outils

### 13 · Les métadonnées des répliques sont toujours vides — reproduit

[Lecture de document](../src/server/handlers/documents.rs#L831) · [Calcul des répliques](../crates/solidb-cluster/src/sharding/coordinator.rs#L3009)

Avec deux nœuds sains, deux partitions et un facteur de réplication de deux, les deux réponses à la lecture de la clé `a` indiquent `_replicas:[]`. La fonction consulte une table sans nom de base ni de collection et renvoie un vecteur vide dans les deux branches. Interroger le placement réel de la partition, y compris pour les clés de partitionnement personnalisées. Ce champ ne permet pas de déduire le nombre de copies physiques.

### 14 · La distribution des blobs compte les pairs à zéro — reproduit

[Statistiques distantes](../crates/solidb-cluster/src/sharding/blob_rebalance.rs#L507) · [Rapport HTTP](../src/server/handlers/cluster.rs#L796)

Après envoi d’un fichier de 128 000 octets, chaque nœud rapporte un bloc local et zéro sur l’autre nœud. Les deux réponses indiquent un déséquilibre de 1,0. Le lecteur distant renvoie une structure vide sans interroger le pair. Collecter les mesures réelles ou marquer les données comme indisponibles. Ne pas décider d’un rééquilibrage sur ces valeurs.

### 15 · Le client mobile simule la résolution de conflits — lecture du code

[Interface mobile](../clients/rust-client/src/mobile_ffi.rs#L326) · [Gestionnaire local](../clients/rust-client/src/sync/manager.rs#L273)

Les méthodes de lecture des abonnements et conflits renvoient toujours une liste vide. La résolution ignore la clé, la stratégie et les données, puis renvoie un succès. La correction précédente de la file hors ligne ne couvre pas ces méthodes. Lire les abonnements persistés et signaler explicitement les opérations indisponibles. Tester depuis les bindings mobiles.

### 16 · Le terminal peut afficher un total tronqué et l’admin conserve un curseur inutile — API reproduite, interfaces relues

[Client terminal](../crates/solidb-cli/src/tui/client.rs#L123) · [Affichage](../crates/solidb-cli/src/tui/views/query.rs#L125) · [Admin](../admin/app/controllers/query_controller.sl#L126) · [Serveur](../src/server/cursor_store.rs#L87)

Pour `FOR i IN 1..1201 RETURN i`, la première réponse contient 1 000 lignes et un curseur de 201 lignes. La réponse en cache contient les 1 201 lignes. Le terminal ne décode ni l’identifiant ni l’indicateur de continuation et annonce la taille du premier lot. L’admin signale bien sa limite de 200 lignes, mais ne ferme pas le curseur abandonné. Le serveur conserve les lignes restantes jusqu’à éviction ou expiration. Paginer le terminal ou indiquer le total et la limite. Fermer explicitement tout curseur que l’interface ne propose pas de poursuivre.

### 17 · Les essais Autopilot terminés ne sont jamais évincés — lecture du code

[Limite et éviction](../src/server/handlers/advisor.rs#L252) · [Fin d’essai](../src/server/handlers/advisor.rs#L330)

L’éviction ne retient que les séries sans essai. Les états terminés, y compris les refus de création, gardent leur emplacement. Si les 1 024 emplacements ont tous un essai, la fonction abandonne toute nouvelle empreinte, y compris pour les régressions d’autres bases. Une collection supprimée ne libère pas son emplacement. Rendre les essais terminés évincables et vérifier la reprise après saturation. Ce seuil n’a pas été atteint en essai réel.

### 18 · Plusieurs scripts de test peuvent arrêter des processus indépendants — lecture du code

[Cluster complet](../scripts/test_cluster_full.sh#L66) · [Import](../scripts/test_import_distribution.sh#L20) · [Lenteur](../scripts/reproduce_slowness.sh#L20) · [Mesure distribuée](../scripts/benchmark_scatter_gather.sh#L22)

Le premier script sélectionne des processus par numéro de port dans leur ligne de commande. Les autres emploient des motifs globaux et des répertoires temporaires fixes. Les cinq scripts corrigés au précédent audit ne couvrent pas ces quatre fichiers. Conserver les PID des enfants et créer un répertoire par exécution. Seule la syntaxe a été contrôlée pour ces scripts.

### 19 · La suppression d’une vue demeure composée de deux écritures — lecture du code

[Suppression](../src/server/handlers/collections/lifecycle.rs#L282) · [Retrait de la collection](../src/server/handlers/collections/lifecycle.rs#L412)

La collection est supprimée avant l’entrée de catalogue. Une interruption entre ces opérations peut laisser une définition orpheline. Le contrôle de l’identité protège une éventuelle nouvelle collection mais ne répare pas ce catalogue. Publier les deux changements ensemble ou journaliser l’intention et la terminer à la reprise. Ajouter une injection de panne exactement à cette frontière. Les scénarios génériques de panne ne testent pas ce point précis.

## Étendue et résultats

Inventaire de 3 399 fichiers suivis, dont 805 fichiers Rust. La revue combine suites automatisées, lecture des chemins critiques et essais comparatifs. Elle ne constitue pas une relecture manuelle ligne par ligne de chaque fichier. Les outils de test et les serveurs ont utilisé des données temporaires. Aucun changement de code d’exécution n’a été apporté par cet audit.

| Périmètre | Contrôles effectués |
|---|---|
| Moteur, API, pilotes, outils | 3 387 tests réussis, 16 ignorés sur le paquet principal avec Lua via rbuild. Inclut les tests des binaires et d’intégration. |
| Bibliothèques internes | 312 cluster, 552 SDBQL, 297 stockage, 215 sdbql-core, 17 SQL, 57 types, 11 KV, 47 client Rust, 67 CLI et 25 tray réussis. Trois tests ignorés. |
| Persistance et reprise | Huit scénarios réussis sur le serveur recompilé, avec arrêts brutaux, corruption et isolation par curseur, SDBQL, documents et pilote. Tests de contraintes, compteurs, TTL, caches et historique inclus dans les suites. |
| Requêtes et analytique | Tests de langage, optimisations, agrégations, séries temporelles, fenêtres, colonnes et Arrow. Cinq contrôles SQL directs ont donné les résultats attendus sur groupes vides, NULL, filtres, tri et pagination. |
| Recherche et graphes | Suites de recherche hybride, plein texte, vecteurs, multivecteurs, traversées et graphes. Index cosinus de dimension 2 retrouvé avec un vecteur après restauration. Les graphes nommés ont révélé le constat 06. |
| Cluster, synchronisation et temps réel | Trois essais locaux à deux nœuds, avec élection et journal de réplication. Vérification du placement déclaré, des vues, des documents suivants et des statistiques de blobs. Suites WebSocket et changefeed, lecture de la propagation des erreurs. |
| Sauvegardes et données binaires | Allers-retours avec dump et restore, collections ordinaires, arêtes, graphes, vues, versionnage, index et rétention. Fichier de 1 280 000 octets identique après restauration, plage de 499 999 à 500 020 incluse identique. |
| Automatisation, scripts et accès | Suites Lua, REPL, déclencheurs, files de tâches, authentification, autorisation et politiques de lignes. Analyse du conseiller d’index, budget et refus explicite. |
| Clients | 8 cas communs réussis dans chacun des clients Go, JavaScript, PHP, Python et Ruby. Tests du SDK Rust en complément. |
| Applications | 298 tests admin et 66 tests documentation réussis. Couverture mesurée par Soli de 93,4 % et 93,3 %. |
| Livraison | Formatage Rust, Clippy avec avertissements bloquants, synchronisation de la documentation et syntaxe Bash de 47 scripts réussis. Vérification hors ligne de cinq fichiers Cargo.lock sur la base locale de 1 641 avis. Lecture ciblée de Docker, Compose, Kubernetes, CI, de l’extension VS Code et de l’utilitaire Windows. |

**Total Rust** — 4 987 réussites, 19 ignorés, zéro échec final. Les sous-processus de certains tests sont marqués ignorés par le lanceur principal et pilotés par leur test parent. Les contrôles nécessitant des sockets locales ont été rejoués hors du bac à sable après refus d’écoute. Les scénarios complémentaires détaillés dans les constats ne sont pas inclus dans le total des tests automatisés réussis.

**Limites** — Pas de déploiement Docker ou Kubernetes, d’exécution native Windows ou mobile, de test interactif dans VS Code, de campagne de fuzzing prolongée, de nouvelle mesure de rappel vectoriel à grande échelle, ni de campagne sur plusieurs machines réelles. Les clients Elixir, Laravel, les autres intégrations et les applications d’exemple n’ont pas été exécutés. L’analyse des dépendances reposait sur le cache local. Les scénarios spécifiques ont été exécutés sur des bases jetables et restent à intégrer aux tests de non-régression.

## Rejouer les contrôles principaux

Depuis la racine du dépôt, sur un environnement réservé aux tests avec une instance jetable pour les clients et les applications. Exécuter la suite principale sur le serveur de compilation selon les consignes du projet.

```bash
rbuild test db --profile ci --features lua --lib --bins --tests --no-fail-fast
cargo test --profile ci --lib -p solidb-cluster -p solidb-sdbql -p solidb-storage --no-fail-fast
cargo test --profile ci --lib -p solidb-client -p solidb-kv -p solidb-types
cargo test --profile ci --lib -p sdbql-core -p solidb-sql
cargo test --profile ci --lib -p solidb-cli
cargo test --profile ci --config 'profile.ci.inherits="dev"' --manifest-path tray/Cargo.toml --lib
cargo build --profile ci --features lua --bin solidb --bin solidb-dump --bin solidb-restore
bash faults/ci.sh target/ci/solidb faults/target/release/solidb-faults "$(mktemp -d)"
cargo fmt --all -- --check
scripts/check_docs_sync.sh
```

Le banc de panne doit être compilé au préalable selon [CLAUDE.md](../CLAUDE.md#L37). Les tests de conformité suivent [le protocole commun aux cinq clients](../clients/conformance/README.md). Pour chaque application Soli, la commande utilisée dans sa copie de test est `soli test --coverage --coverage-min 90.0`.
