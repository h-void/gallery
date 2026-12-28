//! Unsupervised character clustering for the autonomous organization pipeline (RFC ch. 6).
//! Official `ccip-caformer_b36-24` half-cosine diff -> cos:
//! pair 0.21323 -> 0.5735, DBSCAN eps 0.14132 -> 0.7174, OPTICS eps 0.21196 -> 0.5761.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

pub const DEFAULT_MIN_SIMILARITY: f32 = 0.7174;
pub const PREFILTER_MIN_SIMILARITY: f32 = 0.7174;
pub const PREFILTER_MIN_GAP: f32 = 0.04;
pub const FOLD_SIMILARITY: f32 = 0.95;
pub const DIVERSE_MIN_DISTANCE: f32 = 0.05;

#[derive(Debug, Clone, PartialEq)]
pub struct CharacterCluster {
    pub members: Vec<usize>,
    pub medoid: usize,
    pub diverse: Option<usize>,
    pub mean_similarity: f32,
    pub is_all_duplicates: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClusterResult {
    pub clusters: Vec<CharacterCluster>,
    pub noise: Vec<usize>,
    pub fold_groups: Vec<Vec<usize>>,
}

/// Cosine similarity of two L2-normalized vectors (8-lane unrolled dot product).
#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let len = a.len().min(b.len());
    let ((a_chunks, a_rem), (b_chunks, b_rem)) =
        (a[..len].as_chunks::<8>(), b[..len].as_chunks::<8>());
    let mut acc = [0.0f32; 8];
    for (ac, bc) in a_chunks.iter().zip(b_chunks) {
        for lane in 0..8 {
            acc[lane] += ac[lane] * bc[lane];
        }
    }
    let head = (acc[0] + acc[1]) + (acc[2] + acc[3]) + (acc[4] + acc[5]) + (acc[6] + acc[7]);
    a_rem.iter().zip(b_rem).fold(head, |s, (&x, &y)| s + x * y)
}

fn uf_find(p: &mut [usize], mut x: usize) -> usize {
    let mut r = x;
    while p[r] != r {
        r = p[r];
    }
    while p[x] != r {
        let next = p[x];
        p[x] = r;
        x = next;
    }
    r
}

fn fold_components_from_sim(sim: &[f32], n: usize, fold_sim: f32) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..n).collect();
    for i in 0..n {
        for j in (i + 1)..n {
            if sim[i * n + j] >= fold_sim {
                let (ra, rb) = (uf_find(&mut parent, i), uf_find(&mut parent, j));
                parent[ra.max(rb)] = ra.min(rb);
            }
        }
    }
    let mut comps = vec![Vec::new(); n];
    for i in 0..n {
        comps[uf_find(&mut parent, i)].push(i);
    }
    comps.retain(|c| !c.is_empty());
    comps
}

fn medoid_of_from_sim(sim: &[f32], n: usize, indices: &[usize]) -> usize {
    indices
        .iter()
        .copied()
        .min_by(|&a, &b| {
            let cost = |i: usize| -> f32 {
                indices
                    .iter()
                    .filter(|&&j| j != i)
                    .map(|&j| (1.0 - sim[i * n + j]).powi(2))
                    .sum()
            };
            cost(a).total_cmp(&cost(b))
        })
        .unwrap_or(indices[0])
}

#[derive(Copy, Clone)]
struct MergeEdge(f32, usize, usize, u32, u32);

impl PartialEq for MergeEdge {
    fn eq(&self, o: &Self) -> bool {
        self.0.to_bits() == o.0.to_bits()
            && (self.1, self.2, self.3, self.4) == (o.1, o.2, o.3, o.4)
    }
}
impl Eq for MergeEdge {}
impl Ord for MergeEdge {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.total_cmp(&self.0)
            .then_with(|| o.1.cmp(&self.1))
            .then_with(|| o.2.cmp(&self.2))
            .then_with(|| self.3.cmp(&o.3))
            .then_with(|| self.4.cmp(&o.4))
    }
}
impl PartialOrd for MergeEdge {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

fn complete_linkage_from_sim(
    sim: &[f32],
    n: usize,
    reps: &[usize],
    diameter_threshold: f32,
) -> Vec<Vec<usize>> {
    let r = reps.len();
    if r == 0 {
        return Vec::new();
    }
    let mut dist = vec![f32::INFINITY; r * r];
    let mut heap = BinaryHeap::with_capacity(r.saturating_mul(4));
    for i in 0..r {
        for j in (i + 1)..r {
            let d = 1.0 - sim[reps[i] * n + reps[j]];
            dist[i * r + j] = d;
            dist[j * r + i] = d;
            if d <= diameter_threshold {
                heap.push(MergeEdge(d, i, j, 0, 0));
            }
        }
    }
    let mut active = vec![true; r];
    let mut active_list: Vec<usize> = (0..r).collect();
    let mut version = vec![0u32; r];
    let mut members: Vec<Vec<usize>> = (0..r).map(|i| vec![i]).collect();

    while let Some(MergeEdge(d, i, j, vi, vj)) = heap.pop() {
        if !active[i] || !active[j] || version[i] != vi || version[j] != vj {
            continue;
        }
        if !d.is_finite() || d > diameter_threshold {
            break;
        }
        active[j] = false;
        if let Some(pos) = active_list.iter().position(|&x| x == j) {
            active_list.swap_remove(pos);
        }
        version[i] += 1;
        for &k in &active_list {
            if k == i {
                continue;
            }
            let merged = dist[i * r + k].max(dist[j * r + k]);
            dist[i * r + k] = merged;
            dist[k * r + i] = merged;
            if merged <= diameter_threshold {
                let (lo, hi) = if i < k { (i, k) } else { (k, i) };
                heap.push(MergeEdge(merged, lo, hi, version[lo], version[hi]));
            }
        }
        let drained = std::mem::take(&mut members[j]);
        members[i].extend(drained);
    }
    (0..r)
        .filter(|&i| active[i])
        .map(|i| std::mem::take(&mut members[i]))
        .collect()
}

/// Near-duplicate folding + complete-linkage clustering + medoid/diverse selection.
pub fn cluster_unorganized(
    vectors: &[Vec<f32>],
    min_similarity: f32,
) -> anyhow::Result<ClusterResult> {
    if let Some(dim) = vectors.first().map(Vec::len) {
        for v in vectors {
            if v.len() != dim {
                anyhow::bail!("inconsistent embedding dimensions: {dim} vs {}", v.len());
            }
            let norm = dot(v, v).sqrt();
            if !norm.is_finite() || (norm - 1.0).abs() > 1e-3 {
                anyhow::bail!("embedding is not L2-normalized (norm = {norm})");
            }
        }
    }
    let n = vectors.len();
    let mut sim = vec![1.0f32; n * n];
    for i in 0..n {
        for j in (i + 1)..n {
            let s = dot(&vectors[i], &vectors[j]);
            sim[i * n + j] = s;
            sim[j * n + i] = s;
        }
    }
    let components = fold_components_from_sim(&sim, n, FOLD_SIMILARITY);
    let fold_groups = components.iter().filter(|c| c.len() > 1).cloned().collect();
    let reps: Vec<usize> = components
        .iter()
        .map(|g| medoid_of_from_sim(&sim, n, g))
        .collect();
    let rep_clusters = complete_linkage_from_sim(&sim, n, &reps, 1.0 - min_similarity);

    let (mut clusters, mut noise) = (Vec::new(), Vec::new());
    for rc in &rep_clusters {
        let mut members: Vec<usize> = rc
            .iter()
            .flat_map(|&p| components[p].iter().copied())
            .collect();
        members.sort_unstable();
        if members.len() < 2 {
            noise.extend(members);
            continue;
        }
        let is_all_duplicates = rc.len() == 1 && components[rc[0]].len() > 1;
        let medoid = medoid_of_from_sim(&sim, n, &members);
        let diverse = (!is_all_duplicates)
            .then(|| {
                members
                    .iter()
                    .copied()
                    .filter(|&k| k != medoid)
                    .filter_map(|k| {
                        let s = sim[medoid * n + k];
                        let d = 1.0 - s;
                        (s < FOLD_SIMILARITY && d > DIVERSE_MIN_DISTANCE).then_some((d, k))
                    })
                    .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)))
                    .map(|(_, k)| k)
            })
            .flatten();
        let (mut pairs, mut sim_sum) = (0usize, 0.0f32);
        for (pos, &a) in members.iter().enumerate() {
            for &b in &members[pos + 1..] {
                sim_sum += sim[a * n + b];
                pairs += 1;
            }
        }
        clusters.push(CharacterCluster {
            members,
            medoid,
            diverse,
            mean_similarity: if pairs > 0 {
                sim_sum / pairs as f32
            } else {
                0.0
            },
            is_all_duplicates,
        });
    }
    clusters.sort_by(|a, b| {
        b.members
            .len()
            .cmp(&a.members.len())
            .then_with(|| a.members[0].cmp(&b.members[0]))
    });
    noise.sort_unstable();
    Ok(ClusterResult {
        clusters,
        noise,
        fold_groups,
    })
}

/// Stage-1 silent pre-filter gate (RFC ch. 2): clears `PREFILTER_MIN_SIMILARITY` and runner-up gap.
pub fn prefilter_hit(top1: f32, second: Option<f32>) -> bool {
    top1 >= PREFILTER_MIN_SIMILARITY && second.is_none_or(|s| top1 - s >= PREFILTER_MIN_GAP)
}
