# vOSTD sync

The synchronization module provides spin locks, wait queues and guards for guest kernel tasks.

`rcu_worker.rs` moves completed grace-period batches to an ordinary schedulable task. It prebuilds a default worker; an injected scheduler may supply a compatible task factory. Callbacks run without queue locks and may block. Later callbacks require earlier callbacks to return; shutdown does not promise to execute pending callbacks. The pending-batch queue can allocate on growth.
