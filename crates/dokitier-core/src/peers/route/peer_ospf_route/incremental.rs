//! Repair an additive shortest-path tree when link metrics or edges change.
use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Debug, Default)]
pub(super) struct Tree {
    // Store each selected incoming edge. Losing one invalidates exactly
    // the portion below it; an edge outside the tree cannot raise a cost.
    parent: HashMap<PeerId, (PeerId, i64)>,
}
type Routes = HashMap<PeerId, (i64, Option<PeerId>, usize)>;

impl Tree {
    pub(super) fn update(&mut self, edges: &[(PeerId, PeerId, i64)], root: PeerId) -> Routes {
        if edges.iter().any(|e| e.2 <= 0) {
            self.parent.clear();
            return dijkstra_peer_edges(edges, root);
        }
        let mut adj = HashMap::<_, Vec<_>>::new();
        for &(a, b, cost) in edges {
            adj.entry(a).or_default().push((b, cost));
        }
        // Reuse only intact root paths. No stale parent can survive a
        // disconnected component or a simultaneous change of several links.
        let mut dist = HashMap::from([(root, 0i64)]);
        let mut stack = vec![root];
        while let Some(a) = stack.pop() {
            for &(b, w) in adj.get(&a).into_iter().flatten() {
                if self.parent.get(&b) == Some(&(a, w)) && !dist.contains_key(&b) {
                    dist.insert(b, dist[&a].saturating_add(w));
                    stack.push(b);
                }
            }
        }
        let mut todo = BinaryHeap::new();
        // Seed the boundary and all decreases, then visit only improvements.
        for &(a, b, w) in edges {
            if let Some(d) = dist.get(&a) {
                let next = d.saturating_add(w);
                if next < *dist.get(&b).unwrap_or(&i64::MAX) {
                    todo.push((Reverse(next), b));
                }
            }
        }
        while let Some((Reverse(d), a)) = todo.pop() {
            if dist.get(&a).is_some_and(|&old| old <= d) {
                continue;
            }
            dist.insert(a, d);
            for &(b, w) in adj.get(&a).into_iter().flatten() {
                let next = d.saturating_add(w);
                if next < *dist.get(&b).unwrap_or(&i64::MAX) {
                    todo.push((Reverse(next), b));
                }
            }
        }
        // Match the full search's tie order even if only the prefix of an
        // equal-cost path changed. Positive weights make this a DAG.
        self.parent.clear();
        for &(a, b, w) in edges {
            let Some(&cost) = dist.get(&a) else {
                continue;
            };
            if b == root
                || !cost
                    .checked_add(w)
                    .is_some_and(|v| dist.get(&b) == Some(&v))
            {
                continue;
            }
            self.parent
                .entry(b)
                .and_modify(|old| {
                    if (cost, Reverse(a)) < (dist[&old.0], Reverse(old.0)) {
                        *old = (a, w);
                    }
                })
                .or_insert((a, w));
        }
        let mut routes = HashMap::from([(root, (0, Some(root), 0))]);
        for &node in self.parent.keys() {
            let mut cur = node;
            while !routes.contains_key(&cur) {
                stack.push(cur);
                cur = self.parent[&cur].0;
            }
            while let Some(b) = stack.pop() {
                let a = self.parent[&b].0;
                let (_, first, hops) = routes[&a];
                routes.insert(
                    b,
                    (dist[&b], if a == root { Some(b) } else { first }, hops + 1),
                );
            }
        }
        routes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_matches_full_after_flaps_cost_changes_and_partitions() {
        let mut tree = Tree::default();
        for round in 0..80u32 {
            let mut links = vec![];
            for n in 1..=32u32 {
                for offset in [1, 5, 31, 27] {
                    let other = (n + offset - 1) % 32 + 1;
                    if (round % 7 == 0 && n % 2 != other % 2) || (round + n + offset) % 11 == 0 {
                        continue;
                    }
                    links.push((n, other, ((round / 3 + n * offset) % 7 + 1) as i64));
                }
            }
            assert_eq!(
                tree.update(&links, 1),
                dijkstra_peer_edges(&links, 1),
                "round {round}"
            );
        }
    }
}
