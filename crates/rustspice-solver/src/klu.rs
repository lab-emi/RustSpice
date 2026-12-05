//! KLU-Class Circuit Sparse LU Solver (`CircuitSparseLu`):
//! 1. **Maximum Transversal (MC21 / Kuhn augmenting-path matching)** to guarantee a
//!    structurally nonzero diagonal even with zero-diagonal MNA branch equations.
//! 2. **Iterative Tarjan Strongly Connected Components (BTF)** to permute the matrix
//!    into lower block-triangular form $P_{\mathrm{btf}} A Q_{\mathrm{btf}}$, isolating
//!    1x1 blocks (grounded sources, unidirectional stages, gate RC leaves) from coupled
//!    sub-networks.
//! 3. **Approximate Minimum Degree (`AMD` on $B + B^T$)** per diagonal block $B_b$ (via
//!    `faer::sparse::linalg::amd`), preserving the matched nonzero diagonal.
//! 4. **Left-looking Gilbert-Peierls sparse LU (`factor`)** with diagonal-preferring
//!    threshold partial pivoting and exact structural fill tracking.
//! 5. **Zero-allocation pivot-reusing numeric refactorization (`refactor`)** over the
//!    stored topological $(L, U)$ sparsity pattern — doing exact scatter-FMA-gather with
//!    no DFS, no sorting, and no pivoting search, automatically falling back to full
//!    Gilbert-Peierls `factor` whenever pivot growth exceeds the stability bound.

use faer::dyn_stack::{GlobalPodBuffer, PodStack};
use faer::sparse::linalg::amd;
use faer::sparse::SymbolicSparseColMatRef;
use rustspice_core::{CscMatrix, SimError, SimResult};

/// Threshold pivoting tolerance for diagonal preference during Gilbert-Peierls `factor`:
/// if `|x[k]| >= PIVOT_TOL * max_col`, keep the AMD diagonal pivot `k` to preserve low fill.
const PIVOT_TOL: f64 = 1e-3;
/// Relative pivot threshold below which `refactor` aborts and falls back to full `factor`.
const REFACTOR_PIV_REL_TOL: f64 = 1e-12;
/// Maximum allowed multiplier magnitude `|L_ik|` during `refactor` before triggering re-pivoting.
const REFACTOR_MAX_L: f64 = 1e4;
/// Absolute floor below which a pivot is treated as numerically singular.
const ABS_PIV_TINY: f64 = 1e-300;

/// Pre-mapped local CSC pattern of one BTF diagonal block (size $m \ge 2$).
#[derive(Clone, Debug)]
struct BlockPattern {
    /// Start offset in global BTF coordinates (`0..n`).
    offset: usize,
    /// Block dimension $m \ge 2$.
    dim: usize,
    /// Local CSC column pointers (`len == dim + 1`).
    col_ptr: Vec<usize>,
    /// Local CSC row indices (`0..dim`, AMD-permuted, matched diagonal at `r == c`).
    row_idx: Vec<usize>,
    /// For each local CSC slot `p`, `val_map[p]` is the index in the original `csc.values`.
    val_map: Vec<usize>,
}

/// Numeric LU factors and cached pivot pattern for one BTF diagonal block ($m \ge 2$).
#[derive(Clone, Debug)]
struct BlockNumeric {
    /// `row_perm[k] = orig_local_row` chosen as pivot at step `k`.
    row_perm: Vec<usize>,
    /// `row_perm_inv[orig_local_row] = k` (`usize::MAX` while unpivoted during `factor`).
    row_perm_inv: Vec<usize>,
    /// Pre-mapped pivoted target row for each local CSC entry: `scatter_row[p] = row_perm_inv[row_idx[p]]`.
    scatter_row: Vec<usize>,
    /// Unit lower triangular factor `L` in CSC (pivoted row indices `r > j`).
    l_col_ptr: Vec<usize>,
    l_row: Vec<usize>,
    l_val: Vec<f64>,
    /// Strictly upper triangular factor `U` in CSC (pivoted row indices `j < k` in exact topological order).
    u_col_ptr: Vec<usize>,
    u_row: Vec<usize>,
    u_val: Vec<f64>,
    /// Diagonal entries of `U` (`len == dim`).
    u_diag: Vec<f64>,
    /// True once `factor_block` has produced a valid structural `(L, U)` pattern for `refactor`.
    has_pattern: bool,
}

impl BlockNumeric {
    fn new(dim: usize, nnz: usize) -> Self {
        Self {
            row_perm: vec![0; dim],
            row_perm_inv: vec![usize::MAX; dim],
            scatter_row: vec![0; nnz],
            l_col_ptr: Vec::with_capacity(dim + 1),
            l_row: Vec::with_capacity(nnz * 2),
            l_val: Vec::with_capacity(nnz * 2),
            u_col_ptr: Vec::with_capacity(dim + 1),
            u_row: Vec::with_capacity(nnz * 2),
            u_val: Vec::with_capacity(nnz * 2),
            u_diag: vec![0.0; dim],
            has_pattern: false,
        }
    }

    fn known_bytes(&self) -> usize {
        (self.l_val.len() + self.u_val.len() + self.u_diag.len()) * std::mem::size_of::<f64>()
            + (self.l_row.len()
                + self.u_row.len()
                + self.l_col_ptr.len()
                + self.u_col_ptr.len()
                + self.row_perm.len()
                + self.scatter_row.len())
                * std::mem::size_of::<usize>()
    }
}

/// Reusable scratch buffers sized to the largest BTF diagonal block (zero allocations in hot loop).
#[derive(Clone, Debug)]
struct BlockScratch {
    x: Vec<f64>,
    mark_col: Vec<usize>,
    mark_row: Vec<usize>,
    epoch: usize,
    dfs_stack: Vec<(usize, usize)>,
    top_stack: Vec<usize>,
    lower_rows: Vec<usize>,
    block_work: Vec<f64>,
}

impl BlockScratch {
    fn new(max_block_dim: usize) -> Self {
        Self {
            x: vec![0.0; max_block_dim],
            mark_col: vec![0; max_block_dim],
            mark_row: vec![0; max_block_dim],
            epoch: 0,
            dfs_stack: Vec::with_capacity(max_block_dim),
            top_stack: Vec::with_capacity(max_block_dim),
            lower_rows: Vec::with_capacity(max_block_dim),
            block_work: vec![0.0; max_block_dim],
        }
    }

    #[inline]
    fn next_epoch(&mut self) -> usize {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.mark_col.fill(0);
            self.mark_row.fill(0);
            self.epoch = 1;
        }
        self.epoch
    }
}

/// A BTF block descriptor in global lower-block-triangular order.
#[derive(Clone, Copy, Debug)]
enum BtfBlockDesc {
    /// Trivial 1×1 diagonal block at global BTF index `offset`, whose single diagonal
    /// value comes from `orig_csc.values[val_idx]` and reciprocal is stored at `inv_slot`.
    Scalar {
        offset: usize,
        val_idx: usize,
        inv_slot: usize,
    },
    /// Coupled diagonal block ($m \ge 2$) stored at `patterns[block_idx]` / `numerics[block_idx]`.
    Coupled { block_idx: usize },
}

/// Snapshot of numeric factors of a [`CircuitSparseLu`] instance.
#[derive(Clone, Debug)]
pub(crate) struct CircuitKluSnapshot {
    epoch: u64,
    diag_1x1_inv: Vec<f64>,
    off_val: Vec<f64>,
    numerics: Vec<BlockNumeric>,
}

impl CircuitKluSnapshot {
    pub(crate) fn known_bytes(&self) -> usize {
        (self.diag_1x1_inv.len() + self.off_val.len()) * std::mem::size_of::<f64>()
            + self
                .numerics
                .iter()
                .map(BlockNumeric::known_bytes)
                .sum::<usize>()
    }
}

/// Symbolic analysis summary used by [`crate::linear::AdaptiveSparseSolver`] to decide
/// between `CircuitSparseLu` (KLU-class simplicial) and `FaerSupernodal` (BLAS-3 panels
/// for dense-front 3D grids).
#[derive(Clone, Copy, Debug)]
pub(crate) struct CircuitKluStats {
    pub num_blocks: usize,
    pub max_block_dim: usize,
    pub max_block_avg_offdiag_deg: f64,
}

static KLU_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// KLU-class BTF + AMD + Gilbert-Peierls sparse LU solver with zero-allocation `refactor`.
#[derive(Clone)]
pub(crate) struct CircuitSparseLu {
    dim: usize,
    /// Cached sparsity pattern of original `csc` to detect structural changes.
    orig_col_ptr: Vec<usize>,
    orig_row_idx: Vec<usize>,
    /// Global BTF row permutation: `row_btf_to_orig[new_r] = orig_r`.
    row_btf_to_orig: Vec<usize>,
    /// Global BTF column permutation: `col_btf_to_orig[new_c] = orig_c`.
    col_btf_to_orig: Vec<usize>,
    /// Ordered list of BTF blocks from `0` to `num_blocks - 1` (lower block triangular).
    blocks: Vec<BtfBlockDesc>,
    /// Reciprocals of 1×1 BTF diagonal blocks.
    diag_1x1_inv: Vec<f64>,
    /// Pre-mapped patterns for coupled blocks ($m \ge 2$).
    patterns: Vec<BlockPattern>,
    /// Numeric factors for coupled blocks ($m \ge 2$).
    numerics: Vec<BlockNumeric>,
    /// Strictly lower off-diagonal BTF entries indexed by global BTF column `new_c`:
    /// entries `off_col_ptr[c]..off_col_ptr[c + 1]` have `off_row[p] >= block_end(c)`.
    off_col_ptr: Vec<usize>,
    off_row: Vec<usize>,
    off_val_map: Vec<usize>,
    off_val: Vec<f64>,
    /// Global solve workspace (`len == dim`).
    rhs_btf: Vec<f64>,
    /// Reusable per-block factorization workspace.
    scratch: BlockScratch,
    /// Analysis stats for tier selection.
    pub(crate) stats: CircuitKluStats,
    /// True when numeric factors are valid for `solve` / `solve_transpose`.
    valid: bool,
    /// Unique symbolic epoch for snapshot validation.
    epoch: u64,
}

impl std::fmt::Debug for CircuitSparseLu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CircuitSparseLu")
            .field("dim", &self.dim)
            .field("num_blocks", &self.stats.num_blocks)
            .field("max_block_dim", &self.stats.max_block_dim)
            .field("valid", &self.valid)
            .finish()
    }
}

impl CircuitSparseLu {
    /// Performs symbolic BTF + AMD analysis on `csc` once per circuit topology.
    pub(crate) fn try_new(csc: &CscMatrix<f64>) -> SimResult<Self> {
        let n = csc.nrows;
        if n == 0 || csc.ncols != n {
            return Err(SimError::SingularMatrix { index: 0 });
        }

        // Step 1: Maximum transversal (column -> matched row) so every diagonal is structurally nonzero.
        let (row_match, col_match) = max_transversal(csc)?;

        // Step 2: Iterative Tarjan SCC on directed graph `j -> i` where `A[row_match[i], j] != 0`.
        // Reversing Tarjan's emission order yields lower block-triangular form:
        // every nonzero `A[row_match[i], j]` satisfies `block(i) >= block(j)`.
        let scc_blocks = tarjan_btf_blocks(csc, &col_match);

        // Step 3: Build per-block AMD ordering (for blocks with m >= 2) and global BTF permutations.
        let mut row_btf_to_orig = vec![0usize; n];
        let mut col_btf_to_orig = vec![0usize; n];
        let mut row_orig_to_btf = vec![0usize; n];
        let mut vertex_to_block = vec![0usize; n];
        let mut blocks = Vec::with_capacity(scc_blocks.len());
        let mut patterns = Vec::new();
        let mut numerics = Vec::new();
        let mut num_scalars = 0usize;
        let mut max_block_dim = 1usize;
        let mut max_block_avg_offdiag_deg = 0.0_f64;

        // First assign each vertex to its block id so we can filter block-local vs off-diagonal entries.
        for (b_id, verts) in scc_blocks.iter().enumerate() {
            for &v in verts {
                vertex_to_block[v] = b_id;
            }
        }

        // Local index table reused across blocks (`usize::MAX` outside current block).
        let mut local_idx = vec![usize::MAX; n];
        let mut global_cursor = 0usize;

        for (b_id, verts) in scc_blocks.iter().enumerate() {
            let m = verts.len();
            if m == 1 {
                let v = verts[0];
                let orig_r = row_match[v];
                let orig_c = v;
                // Find the matched diagonal CSC slot in column `orig_c`.
                let col_start = csc.col_ptr[orig_c];
                let col_end = csc.col_ptr[orig_c + 1];
                let diag_slot = csc.row_idx[col_start..col_end]
                    .iter()
                    .position(|&r| r == orig_r)
                    .map(|off| col_start + off)
                    .ok_or(SimError::SingularMatrix { index: orig_c })?;
                row_btf_to_orig[global_cursor] = orig_r;
                col_btf_to_orig[global_cursor] = orig_c;
                row_orig_to_btf[orig_r] = global_cursor;
                blocks.push(BtfBlockDesc::Scalar {
                    offset: global_cursor,
                    val_idx: diag_slot,
                    inv_slot: num_scalars,
                });
                num_scalars += 1;
                global_cursor += 1;
                continue;
            }

            // Coupled block of size m >= 2: build raw local CSC for AMD ordering.
            for (loc, &v) in verts.iter().enumerate() {
                local_idx[v] = loc;
            }

            let mut raw_col_ptr = Vec::with_capacity(m + 1);
            let mut raw_row_idx = Vec::new();
            raw_col_ptr.push(0);
            for &v_col in verts {
                for p in csc.col_ptr[v_col]..csc.col_ptr[v_col + 1] {
                    let v_row = col_match[csc.row_idx[p]];
                    if vertex_to_block[v_row] == b_id {
                        raw_row_idx.push(local_idx[v_row]);
                    }
                }
                raw_col_ptr.push(raw_row_idx.len());
            }

            // Run AMD on B + B^T (for m >= 4; tiny 2x2/3x3 blocks keep natural order).
            let mut amd_perm: Vec<usize> = (0..m).collect();
            let mut amd_perm_inv: Vec<usize> = (0..m).collect();
            if m >= 4 {
                let sym_b = SymbolicSparseColMatRef::new_unsorted_checked(
                    m,
                    m,
                    &raw_col_ptr,
                    None,
                    &raw_row_idx,
                );
                if let Ok(req) = amd::order_maybe_unsorted_req::<usize>(m, raw_row_idx.len()) {
                    let mut mem = GlobalPodBuffer::new(req);
                    if amd::order_maybe_unsorted(
                        &mut amd_perm,
                        &mut amd_perm_inv,
                        sym_b,
                        amd::Control::default(),
                        PodStack::new(&mut mem),
                    )
                    .is_err()
                    {
                        for i in 0..m {
                            amd_perm[i] = i;
                            amd_perm_inv[i] = i;
                        }
                    }
                }
            }

            // Build AMD-reordered local CSC (`perm[new] = old`, `perm_inv[old] = new`).
            let mut b_col_ptr = Vec::with_capacity(m + 1);
            let mut b_row_idx = Vec::with_capacity(raw_row_idx.len());
            let mut b_val_map = Vec::with_capacity(raw_row_idx.len());
            let mut col_tmp: Vec<(usize, usize)> = Vec::new();
            b_col_ptr.push(0);

            for (new_c, &old_loc_c) in amd_perm.iter().enumerate() {
                let v_col = verts[old_loc_c];
                let orig_r = row_match[v_col];
                row_btf_to_orig[global_cursor + new_c] = orig_r;
                col_btf_to_orig[global_cursor + new_c] = v_col;
                row_orig_to_btf[orig_r] = global_cursor + new_c;

                col_tmp.clear();
                for p in csc.col_ptr[v_col]..csc.col_ptr[v_col + 1] {
                    let v_row = col_match[csc.row_idx[p]];
                    if vertex_to_block[v_row] == b_id {
                        let new_r = amd_perm_inv[local_idx[v_row]];
                        col_tmp.push((new_r, p));
                    }
                }
                col_tmp.sort_unstable_by_key(|&(r, _)| r);
                for &(r, orig_p) in &col_tmp {
                    b_row_idx.push(r);
                    b_val_map.push(orig_p);
                }
                b_col_ptr.push(b_row_idx.len());
            }

            // Clean local_idx entries for this block.
            for &v in verts {
                local_idx[v] = usize::MAX;
            }

            let block_nnz = b_row_idx.len();
            if m > max_block_dim {
                max_block_dim = m;
                max_block_avg_offdiag_deg = block_nnz.saturating_sub(m) as f64 / (m as f64);
            }

            let block_idx = patterns.len();
            patterns.push(BlockPattern {
                offset: global_cursor,
                dim: m,
                col_ptr: b_col_ptr,
                row_idx: b_row_idx,
                val_map: b_val_map,
            });
            numerics.push(BlockNumeric::new(m, block_nnz));
            blocks.push(BtfBlockDesc::Coupled { block_idx });
            global_cursor += m;
        }
        debug_assert_eq!(global_cursor, n);

        // Step 4: Build off-diagonal CSC structure in global BTF coordinates.
        // Because the blocks are lower block-triangular, every off-diagonal entry in global
        // BTF column `new_c` (inside block spanning `blk_start..blk_end`) has `new_r >= blk_end`.
        let mut col_block_end = vec![0usize; n];
        for blk in &blocks {
            match *blk {
                BtfBlockDesc::Scalar { offset, .. } => {
                    col_block_end[offset] = offset + 1;
                }
                BtfBlockDesc::Coupled { block_idx } => {
                    let pat = &patterns[block_idx];
                    let end = pat.offset + pat.dim;
                    for slot in &mut col_block_end[pat.offset..end] {
                        *slot = end;
                    }
                }
            }
        }

        let mut off_col_ptr = Vec::with_capacity(n + 1);
        let mut off_row = Vec::new();
        let mut off_val_map = Vec::new();
        off_col_ptr.push(0);
        for new_c in 0..n {
            let orig_c = col_btf_to_orig[new_c];
            let blk_end = col_block_end[new_c];
            for p in csc.col_ptr[orig_c]..csc.col_ptr[orig_c + 1] {
                let new_r = row_orig_to_btf[csc.row_idx[p]];
                if new_r >= blk_end {
                    off_row.push(new_r);
                    off_val_map.push(p);
                }
            }
            off_col_ptr.push(off_row.len());
        }

        let off_val = vec![0.0; off_row.len()];
        let stats = CircuitKluStats {
            num_blocks: blocks.len(),
            max_block_dim,
            max_block_avg_offdiag_deg,
        };

        Ok(Self {
            dim: n,
            orig_col_ptr: csc.col_ptr.clone(),
            orig_row_idx: csc.row_idx.clone(),
            row_btf_to_orig,
            col_btf_to_orig,
            blocks,
            diag_1x1_inv: vec![0.0; num_scalars],
            patterns,
            numerics,
            off_col_ptr,
            off_row,
            off_val_map,
            off_val,
            rhs_btf: vec![0.0; n],
            scratch: BlockScratch::new(max_block_dim),
            stats,
            valid: false,
            epoch: KLU_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        })
    }

    #[inline]
    pub(crate) fn is_valid(&self) -> bool {
        self.valid
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    pub(crate) fn known_bytes(&self) -> usize {
        (self.diag_1x1_inv.len() + self.off_val.len()) * std::mem::size_of::<f64>()
            + self
                .numerics
                .iter()
                .map(BlockNumeric::known_bytes)
                .sum::<usize>()
    }

    pub(crate) fn snapshot(&self) -> Option<CircuitKluSnapshot> {
        if !self.valid {
            return None;
        }
        Some(CircuitKluSnapshot {
            epoch: self.epoch,
            diag_1x1_inv: self.diag_1x1_inv.clone(),
            off_val: self.off_val.clone(),
            numerics: self.numerics.clone(),
        })
    }

    pub(crate) fn restore(&mut self, snap: &CircuitKluSnapshot) -> bool {
        if self.epoch != snap.epoch
            || self.diag_1x1_inv.len() != snap.diag_1x1_inv.len()
            || self.off_val.len() != snap.off_val.len()
            || self.numerics.len() != snap.numerics.len()
        {
            return false;
        }
        self.diag_1x1_inv.copy_from_slice(&snap.diag_1x1_inv);
        self.off_val.copy_from_slice(&snap.off_val);
        for (dst, src) in self.numerics.iter_mut().zip(snap.numerics.iter()) {
            *dst = src.clone();
        }
        self.valid = true;
        true
    }

    pub(crate) fn swap_snapshot(
        &mut self,
        mut snap: CircuitKluSnapshot,
    ) -> Result<Option<CircuitKluSnapshot>, CircuitKluSnapshot> {
        if self.epoch != snap.epoch
            || self.diag_1x1_inv.len() != snap.diag_1x1_inv.len()
            || self.off_val.len() != snap.off_val.len()
            || self.numerics.len() != snap.numerics.len()
        {
            return Err(snap);
        }
        let was_valid = self.valid;
        std::mem::swap(&mut self.diag_1x1_inv, &mut snap.diag_1x1_inv);
        std::mem::swap(&mut self.off_val, &mut snap.off_val);
        std::mem::swap(&mut self.numerics, &mut snap.numerics);
        self.valid = true;
        Ok(was_valid.then_some(snap))
    }

    /// Factorizes `csc`, using the zero-allocation pivot-reusing `refactor` fast path whenever
    /// a block already has a valid structural `(L, U)` pattern and pivots stay well-conditioned,
    /// falling back to full Gilbert-Peierls partial-pivoting `factor` per block if needed.
    pub(crate) fn factorize(&mut self, csc: &CscMatrix<f64>) -> SimResult<()> {
        if self.orig_col_ptr != csc.col_ptr || self.orig_row_idx != csc.row_idx {
            *self = Self::try_new(csc)?;
        }
        self.valid = false;

        let vals = csc.values.as_slice();
        // Fast finite check across all entries.
        let mut bad = false;
        for &v in vals {
            bad |= (v.to_bits() & 0x7ff0_0000_0000_0000) == 0x7ff0_0000_0000_0000;
        }
        if bad {
            return Err(SimError::SingularMatrix { index: 0 });
        }

        // Gather off-diagonal BTF values for cached forward/transpose solves.
        for (dst, &orig_p) in self.off_val.iter_mut().zip(self.off_val_map.iter()) {
            *dst = vals[orig_p];
        }

        // Factor every BTF diagonal block.
        for blk in &self.blocks {
            match *blk {
                BtfBlockDesc::Scalar {
                    offset,
                    val_idx,
                    inv_slot,
                } => {
                    let d = vals[val_idx];
                    if d.abs() <= ABS_PIV_TINY || !d.is_finite() {
                        return Err(SimError::SingularMatrix { index: offset });
                    }
                    self.diag_1x1_inv[inv_slot] = 1.0 / d;
                }
                BtfBlockDesc::Coupled { block_idx } => {
                    let pat = &self.patterns[block_idx];
                    let num = &mut self.numerics[block_idx];
                    let refactored = if num.has_pattern {
                        refactor_block(pat, num, vals, &mut self.scratch)
                    } else {
                        false
                    };
                    if !refactored {
                        factor_block(pat, num, vals, &mut self.scratch)?;
                    }
                }
            }
        }

        self.valid = true;
        Ok(())
    }

    /// Solves $A x = \mathrm{rhs}$ using the cached BTF + per-block LU factors.
    pub(crate) fn solve(&mut self, rhs: &[f64], x: &mut [f64]) -> SimResult<()> {
        if !self.valid {
            return Err(SimError::SingularMatrix { index: 0 });
        }
        let n = self.dim;
        // Permute RHS into global BTF row order.
        for (new_r, &orig_r) in self.row_btf_to_orig.iter().enumerate() {
            self.rhs_btf[new_r] = rhs[orig_r];
        }

        // Forward block substitution (lower block triangular).
        for blk in &self.blocks {
            let (blk_start, blk_end) = match *blk {
                BtfBlockDesc::Scalar {
                    offset, inv_slot, ..
                } => {
                    self.rhs_btf[offset] *= self.diag_1x1_inv[inv_slot];
                    (offset, offset + 1)
                }
                BtfBlockDesc::Coupled { block_idx } => {
                    let pat = &self.patterns[block_idx];
                    let num = &self.numerics[block_idx];
                    let start = pat.offset;
                    let end = start + pat.dim;
                    solve_block(
                        pat.dim,
                        num,
                        &mut self.rhs_btf[start..end],
                        &mut self.scratch.block_work[..pat.dim],
                    );
                    (start, end)
                }
            };

            // Scatter-subtract lower off-diagonal contributions from solved columns `blk_start..blk_end`.
            for c in blk_start..blk_end {
                let xc = self.rhs_btf[c];
                if xc != 0.0 {
                    let p_start = self.off_col_ptr[c];
                    let p_end = self.off_col_ptr[c + 1];
                    for p in p_start..p_end {
                        self.rhs_btf[self.off_row[p]] -= self.off_val[p] * xc;
                    }
                }
            }
        }

        // Unpermute solution from global BTF column order back to original coordinates.
        let mut bad = false;
        for (new_c, &orig_c) in self.col_btf_to_orig.iter().enumerate().take(n) {
            let v = self.rhs_btf[new_c];
            bad |= (v.to_bits() & 0x7ff0_0000_0000_0000) == 0x7ff0_0000_0000_0000;
            x[orig_c] = v;
        }
        if bad {
            return Err(SimError::SingularMatrix { index: 0 });
        }
        Ok(())
    }

    /// Solves the transposed system $A^T \lambda = \mathrm{rhs}$ using the cached BTF + LU factors.
    pub(crate) fn solve_transpose(&mut self, rhs: &[f64], lambda: &mut [f64]) -> SimResult<()> {
        if !self.valid {
            return Err(SimError::SingularMatrix { index: 0 });
        }
        let n = self.dim;
        // Permute RHS into global BTF column order (`(P A Q)^T = Q^T A^T P^T`).
        for (new_c, &orig_c) in self.col_btf_to_orig.iter().enumerate() {
            self.rhs_btf[new_c] = rhs[orig_c];
        }

        // Backward block substitution (upper block triangular in A^T).
        for blk in self.blocks.iter().rev() {
            match *blk {
                BtfBlockDesc::Scalar {
                    offset, inv_slot, ..
                } => {
                    let mut sum = self.rhs_btf[offset];
                    for p in self.off_col_ptr[offset]..self.off_col_ptr[offset + 1] {
                        sum -= self.off_val[p] * self.rhs_btf[self.off_row[p]];
                    }
                    self.rhs_btf[offset] = sum * self.diag_1x1_inv[inv_slot];
                }
                BtfBlockDesc::Coupled { block_idx } => {
                    let pat = &self.patterns[block_idx];
                    let num = &self.numerics[block_idx];
                    let start = pat.offset;
                    let end = start + pat.dim;
                    for c in start..end {
                        let mut sum = self.rhs_btf[c];
                        for p in self.off_col_ptr[c]..self.off_col_ptr[c + 1] {
                            sum -= self.off_val[p] * self.rhs_btf[self.off_row[p]];
                        }
                        self.rhs_btf[c] = sum;
                    }
                    solve_block_transpose(
                        pat.dim,
                        num,
                        &mut self.rhs_btf[start..end],
                        &mut self.scratch.block_work[..pat.dim],
                    );
                }
            }
        }

        // Unpermute result from global BTF row order back to original coordinates.
        let mut bad = false;
        for (new_r, &orig_r) in self.row_btf_to_orig.iter().enumerate().take(n) {
            let v = self.rhs_btf[new_r];
            bad |= (v.to_bits() & 0x7ff0_0000_0000_0000) == 0x7ff0_0000_0000_0000;
            lambda[orig_r] = v;
        }
        if bad {
            return Err(SimError::SingularMatrix { index: 0 });
        }
        Ok(())
    }
}

/// Computes a maximum transversal (zero-free diagonal matching) for `csc`.
/// Returns `(row_match, col_match)` where `row_match[col] = row` and `col_match[row] = col`.
fn max_transversal(csc: &CscMatrix<f64>) -> SimResult<(Vec<usize>, Vec<usize>)> {
    let n = csc.nrows;
    let mut row_match = vec![usize::MAX; n];
    let mut col_match = vec![usize::MAX; n];

    // Fast pass 1: immediately match structurally nonzero diagonal entries `A[j, j]`.
    for j in 0..n {
        if csc.diag_idx[j] < csc.values.len() {
            row_match[j] = j;
            col_match[j] = j;
        }
    }

    // Fast pass 2: greedy matching for remaining unmatched columns (handles singleton branches).
    for j in 0..n {
        if row_match[j] != usize::MAX {
            continue;
        }
        for &r in &csc.row_idx[csc.col_ptr[j]..csc.col_ptr[j + 1]] {
            if col_match[r] == usize::MAX {
                row_match[j] = r;
                col_match[r] = j;
                break;
            }
        }
    }

    // Pass 3: iterative Kuhn/MC21 augmenting-path DFS for any remaining unmatched columns.
    let mut seen_row = vec![0usize; n];
    let mut epoch = 0usize;
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut parent_col = vec![usize::MAX; n];
    let mut chosen_row = vec![usize::MAX; n];

    for start_col in 0..n {
        if row_match[start_col] != usize::MAX {
            continue;
        }
        epoch += 1;
        stack.clear();
        stack.push((start_col, csc.col_ptr[start_col]));
        parent_col[start_col] = usize::MAX;
        let mut found_col = usize::MAX;
        let mut found_row = usize::MAX;

        'dfs: while let Some((col, mut ptr)) = stack.pop() {
            let end = csc.col_ptr[col + 1];
            // First look ahead for an immediately free row in `col` (cheap heuristic).
            for &r in &csc.row_idx[ptr..end] {
                if col_match[r] == usize::MAX {
                    found_col = col;
                    found_row = r;
                    break 'dfs;
                }
            }
            while ptr < end {
                let r = csc.row_idx[ptr];
                ptr += 1;
                if seen_row[r] == epoch {
                    continue;
                }
                seen_row[r] = epoch;
                let next_col = col_match[r];
                if next_col == usize::MAX {
                    found_col = col;
                    found_row = r;
                    break 'dfs;
                }
                stack.push((col, ptr));
                parent_col[next_col] = col;
                chosen_row[next_col] = r;
                stack.push((next_col, csc.col_ptr[next_col]));
                break;
            }
        }

        if found_col == usize::MAX {
            return Err(SimError::SingularMatrix { index: start_col });
        }

        // Augment along the discovered path back to `start_col`.
        let mut c = found_col;
        let mut r = found_row;
        loop {
            row_match[c] = r;
            col_match[r] = c;
            let prev_c = parent_col[c];
            if prev_c == usize::MAX {
                break;
            }
            r = chosen_row[c];
            c = prev_c;
        }
    }

    Ok((row_match, col_match))
}

/// Iterative Tarjan SCC on the matched matrix graph (edge `j -> col_match[r]` for `A[r, j] != 0`),
/// returning blocks in **lower block-triangular order** (`block(row) >= block(col)`).
fn tarjan_btf_blocks(csc: &CscMatrix<f64>, col_match: &[usize]) -> Vec<Vec<usize>> {
    let n = csc.nrows;
    let mut index = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::with_capacity(n);
    let mut dfs_stack: Vec<(usize, usize)> = Vec::with_capacity(n);
    let mut next_index = 0usize;
    let mut sccs: Vec<Vec<usize>> = Vec::new();

    for start in 0..n {
        if index[start] != usize::MAX {
            continue;
        }
        index[start] = next_index;
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        dfs_stack.push((start, csc.col_ptr[start]));

        while let Some((v, mut ptr)) = dfs_stack.pop() {
            let end = csc.col_ptr[v + 1];
            let mut descended = false;
            while ptr < end {
                let w = col_match[csc.row_idx[ptr]];
                ptr += 1;
                if w == v {
                    continue;
                }
                if index[w] == usize::MAX {
                    dfs_stack.push((v, ptr));
                    index[w] = next_index;
                    lowlink[w] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    dfs_stack.push((w, csc.col_ptr[w]));
                    descended = true;
                    break;
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(index[w]);
                }
            }
            if descended {
                continue;
            }
            if lowlink[v] == index[v] {
                let mut comp = Vec::new();
                while let Some(w) = tarjan_stack.pop() {
                    on_stack[w] = false;
                    comp.push(w);
                    if w == v {
                        break;
                    }
                }
                sccs.push(comp);
            }
            if let Some(&(parent, _)) = dfs_stack.last() {
                lowlink[parent] = lowlink[parent].min(lowlink[v]);
            }
        }
    }

    // Reverse Tarjan order: edge `j -> i` gave `scc_id(i) <= scc_id(j)`, so reversing yields
    // `block(i) >= block(j)` (lower block-triangular form).
    sccs.reverse();
    sccs
}

/// Zero-allocation pivot-reusing numeric refactorization (`klu_refactor` equivalent).
/// Returns `true` on success, or `false` if any pivot became small/unstable (caller falls back to `factor_block`).
#[inline]
fn refactor_block(
    pat: &BlockPattern,
    num: &mut BlockNumeric,
    orig_values: &[f64],
    scratch: &mut BlockScratch,
) -> bool {
    let m = pat.dim;
    let x = &mut scratch.x[..m];
    let b_col_ptr = pat.col_ptr.as_slice();
    let b_val_map = pat.val_map.as_slice();
    let scatter_row = num.scatter_row.as_slice();
    let l_col_ptr = num.l_col_ptr.as_slice();
    let l_row = num.l_row.as_slice();
    let l_val = num.l_val.as_mut_slice();
    let u_col_ptr = num.u_col_ptr.as_slice();
    let u_row = num.u_row.as_slice();
    let u_val = num.u_val.as_mut_slice();
    let u_diag = num.u_diag.as_mut_slice();

    for k in 0..m {
        // 1. Scatter column `k` of B directly into pivoted row slots.
        let mut col_max = 0.0_f64;
        for p in b_col_ptr[k]..b_col_ptr[k + 1] {
            let v = orig_values[b_val_map[p]];
            x[scatter_row[p]] = v;
            col_max = col_max.max(v.abs());
        }

        // 2. Left-looking sparse triangular solve in pre-sorted topological order of `U[:, k]`.
        for up in u_col_ptr[k]..u_col_ptr[k + 1] {
            let j = u_row[up];
            let mult = x[j];
            u_val[up] = mult;
            x[j] = 0.0;
            if mult != 0.0 {
                for lp in l_col_ptr[j]..l_col_ptr[j + 1] {
                    x[l_row[lp]] -= l_val[lp] * mult;
                }
            }
        }

        // 3. Pivot check.
        let piv = x[k];
        x[k] = 0.0;
        let abs_piv = piv.abs();
        if !piv.is_finite() || abs_piv <= ABS_PIV_TINY || abs_piv < REFACTOR_PIV_REL_TOL * col_max {
            x.fill(0.0);
            return false;
        }
        u_diag[k] = piv;
        let inv_piv = 1.0 / piv;

        // 4. Gather `L[:, k]` and monitor multiplier growth.
        let mut max_l = 0.0_f64;
        for lp in l_col_ptr[k]..l_col_ptr[k + 1] {
            let r = l_row[lp];
            let lv = x[r] * inv_piv;
            x[r] = 0.0;
            l_val[lp] = lv;
            max_l = max_l.max(lv.abs());
        }
        if !max_l.is_finite() || max_l > REFACTOR_MAX_L {
            x.fill(0.0);
            return false;
        }
    }

    true
}

/// Left-looking Gilbert-Peierls sparse LU with diagonal-preferring threshold partial pivoting
/// and exact structural fill tracking (guaranteed superset for subsequent `refactor_block` calls).
fn factor_block(
    pat: &BlockPattern,
    num: &mut BlockNumeric,
    orig_values: &[f64],
    scratch: &mut BlockScratch,
) -> SimResult<()> {
    let m = pat.dim;
    num.has_pattern = false;
    num.row_perm_inv.fill(usize::MAX);
    num.l_col_ptr.clear();
    num.l_row.clear();
    num.l_val.clear();
    num.u_col_ptr.clear();
    num.u_row.clear();
    num.u_val.clear();
    num.l_col_ptr.push(0);
    num.u_col_ptr.push(0);

    let x = &mut scratch.x[..m];
    x.fill(0.0);

    for k in 0..m {
        let ep = scratch.next_epoch();
        scratch.top_stack.clear();
        scratch.lower_rows.clear();

        // 1. Symbolic reach DFS over ALL structural nonzeros in `B[:, k]` (even if numerically zero)
        //    so `(L, U)` captures the exact structural fill invariant for `refactor_block`.
        for &r in &pat.row_idx[pat.col_ptr[k]..pat.col_ptr[k + 1]] {
            let j = num.row_perm_inv[r];
            if j == usize::MAX {
                if scratch.mark_row[r] != ep {
                    scratch.mark_row[r] = ep;
                    scratch.lower_rows.push(r);
                }
            } else if scratch.mark_col[j] != ep {
                scratch.mark_col[j] = ep;
                scratch.dfs_stack.clear();
                scratch.dfs_stack.push((j, num.l_col_ptr[j]));
                while let Some((cur_j, mut lp)) = scratch.dfs_stack.pop() {
                    let l_end = num.l_col_ptr[cur_j + 1];
                    let mut descended = false;
                    while lp < l_end {
                        let r2 = num.l_row[lp];
                        lp += 1;
                        let j2 = num.row_perm_inv[r2];
                        if j2 == usize::MAX {
                            if scratch.mark_row[r2] != ep {
                                scratch.mark_row[r2] = ep;
                                scratch.lower_rows.push(r2);
                            }
                        } else if scratch.mark_col[j2] != ep {
                            scratch.mark_col[j2] = ep;
                            scratch.dfs_stack.push((cur_j, lp));
                            scratch.dfs_stack.push((j2, num.l_col_ptr[j2]));
                            descended = true;
                            break;
                        }
                    }
                    if !descended {
                        scratch.top_stack.push(cur_j);
                    }
                }
            }
        }

        // Reverse post-order -> exact topological order of columns `j < k`.
        scratch.top_stack.reverse();

        // 2. Scatter column `k` of B into `x` (indexed by original local row `r`).
        for p in pat.col_ptr[k]..pat.col_ptr[k + 1] {
            scratch.x[pat.row_idx[p]] = orig_values[pat.val_map[p]];
        }

        // 3. Left-looking numeric elimination along topological `top_stack`.
        for &j in &scratch.top_stack {
            let piv_r = num.row_perm[j];
            let mult = scratch.x[piv_r];
            num.u_row.push(j);
            num.u_val.push(mult);
            scratch.x[piv_r] = 0.0;
            if mult != 0.0 {
                let l_start = num.l_col_ptr[j];
                let l_end = num.l_col_ptr[j + 1];
                for lp in l_start..l_end {
                    let r2 = num.l_row[lp];
                    scratch.x[r2] -= num.l_val[lp] * mult;
                }
            }
        }
        num.u_col_ptr.push(num.u_row.len());

        // 4. Threshold partial pivoting with AMD diagonal preference.
        let mut best_r = usize::MAX;
        let mut max_abs = -1.0_f64;
        for &r in &scratch.lower_rows {
            let v = scratch.x[r].abs();
            if v > max_abs {
                max_abs = v;
                best_r = r;
            }
        }

        let piv_r = if num.row_perm_inv[k] == usize::MAX
            && scratch.mark_row[k] == ep
            && scratch.x[k].abs() >= PIVOT_TOL * max_abs
            && scratch.x[k].abs() > ABS_PIV_TINY
        {
            k
        } else {
            best_r
        };

        if piv_r == usize::MAX
            || !scratch.x[piv_r].is_finite()
            || scratch.x[piv_r].abs() <= ABS_PIV_TINY
        {
            scratch.x[..m].fill(0.0);
            return Err(SimError::SingularMatrix {
                index: pat.offset + k,
            });
        }

        let piv_val = scratch.x[piv_r];
        scratch.x[piv_r] = 0.0;
        num.row_perm[k] = piv_r;
        num.row_perm_inv[piv_r] = k;
        num.u_diag[k] = piv_val;

        let inv_piv = 1.0 / piv_val;
        for &r in &scratch.lower_rows {
            if r != piv_r {
                let lv = scratch.x[r] * inv_piv;
                scratch.x[r] = 0.0;
                num.l_row.push(r);
                num.l_val.push(lv);
            }
        }
        num.l_col_ptr.push(num.l_row.len());
    }

    // 5. Remap `l_row` from original local row indices to final pivoted indices (`0..m`)
    //    and precompute `scatter_row` so `refactor_block`, `solve_block`, and
    //    `solve_block_transpose` run without any `row_perm_inv` indirection.
    for r in &mut num.l_row {
        *r = num.row_perm_inv[*r];
    }
    for (dst, &orig_r) in num.scatter_row.iter_mut().zip(pat.row_idx.iter()) {
        *dst = num.row_perm_inv[orig_r];
    }
    num.has_pattern = true;
    Ok(())
}

/// Forward/backward solve $B_b y = r$ in place (`rhs_and_sol`) using `work` of length `m`.
#[inline]
fn solve_block(m: usize, num: &BlockNumeric, rhs_and_sol: &mut [f64], work: &mut [f64]) {
    // 1. Apply row pivot permutation `w = P_piv * r`.
    for (k, &orig_r) in num.row_perm.iter().enumerate().take(m) {
        work[k] = rhs_and_sol[orig_r];
    }
    // 2. Forward solve `L z = w` (column-oriented CSC).
    for j in 0..m {
        let wj = work[j];
        if wj != 0.0 {
            for lp in num.l_col_ptr[j]..num.l_col_ptr[j + 1] {
                work[num.l_row[lp]] -= num.l_val[lp] * wj;
            }
        }
    }
    // 3. Back solve `U y = z` (column-oriented CSC).
    for k in (0..m).rev() {
        let yk = work[k] / num.u_diag[k];
        work[k] = yk;
        if yk != 0.0 {
            for up in num.u_col_ptr[k]..num.u_col_ptr[k + 1] {
                work[num.u_row[up]] -= num.u_val[up] * yk;
            }
        }
    }
    rhs_and_sol[..m].copy_from_slice(&work[..m]);
}

/// Transpose solve $B_b^T v = g$ in place (`rhs_and_sol`) using `work` of length `m`.
#[inline]
fn solve_block_transpose(m: usize, num: &BlockNumeric, rhs_and_sol: &mut [f64], work: &mut [f64]) {
    work[..m].copy_from_slice(&rhs_and_sol[..m]);
    // 1. Forward solve `U^T z = g`.
    for k in 0..m {
        let mut sum = work[k];
        for up in num.u_col_ptr[k]..num.u_col_ptr[k + 1] {
            sum -= num.u_val[up] * work[num.u_row[up]];
        }
        work[k] = sum / num.u_diag[k];
    }
    // 2. Back solve `L^T u = z`.
    for j in (0..m).rev() {
        let mut sum = work[j];
        for lp in num.l_col_ptr[j]..num.l_col_ptr[j + 1] {
            sum -= num.l_val[lp] * work[num.l_row[lp]];
        }
        work[j] = sum;
    }
    // 3. Unpermute `v = P_piv^T u`.
    for (k, &orig_r) in num.row_perm.iter().enumerate().take(m) {
        rhs_and_sol[orig_r] = work[k];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csc_from_dense(n: usize, a: &[f64]) -> CscMatrix<f64> {
        let mut col_ptr = vec![0usize; n + 1];
        let mut row_idx = Vec::new();
        let mut values = Vec::new();
        let mut diag_idx = vec![usize::MAX; n];
        for c in 0..n {
            for r in 0..n {
                let v = a[r * n + c];
                if v != 0.0 {
                    if r == c {
                        diag_idx[c] = values.len();
                    }
                    row_idx.push(r);
                    values.push(v);
                }
            }
            col_ptr[c + 1] = values.len();
        }
        CscMatrix {
            nrows: n,
            ncols: n,
            col_ptr,
            row_idx,
            values,
            diag_idx,
        }
    }

    #[test]
    fn btf_zero_diagonal_mna_solve_and_transpose() {
        // 5x5 MNA matrix with two zero-diagonal voltage-source branches + resistive ladder + unidirectional stage.
        let n = 5;
        #[rustfmt::skip]
        let a = vec![
            1.0, -1.0,  0.0,  0.0,  1.0,
           -1.0,  2.0, -1.0,  0.0,  0.0,
            0.0, -1.0,  3.0,  0.0,  0.0,
            0.0,  0.0, -2.5,  4.0,  0.0,
            1.0,  0.0,  0.0,  0.0,  0.0,
        ];
        let mut csc = csc_from_dense(n, &a);
        let mut klu = CircuitSparseLu::try_new(&csc).expect("symbolic BTF+AMD");
        // Node 3 is a 1x1 downstream block -> at least 2 BTF blocks.
        assert!(klu.stats.num_blocks >= 2);
        klu.factorize(&csc).expect("first factor");

        let rhs = vec![1.0, -2.0, 3.5, 0.5, 5.0];
        let mut x = vec![0.0; n];
        klu.solve(&rhs, &mut x).expect("solve");
        let mut ax = vec![0.0; n];
        csc.spmv(&x, &mut ax);
        for i in 0..n {
            assert!(
                (ax[i] - rhs[i]).abs() < 1e-12,
                "row {i}: {} vs {}",
                ax[i],
                rhs[i]
            );
        }

        // Transpose solve A^T lambda = rhs
        let mut lam = vec![0.0; n];
        klu.solve_transpose(&rhs, &mut lam)
            .expect("solve_transpose");
        for c in 0..n {
            let mut sum = 0.0;
            for r in 0..n {
                sum += a[r * n + c] * lam[r];
            }
            assert!(
                (sum - rhs[c]).abs() < 1e-12,
                "col {c}: {} vs {}",
                sum,
                rhs[c]
            );
        }

        // Modify numeric values (including activating a previously tiny entry) and exercise `refactor`.
        for v in &mut csc.values {
            if (*v - 2.0).abs() < 1e-9 {
                *v = 5.5;
            }
            if (*v - 4.0).abs() < 1e-9 {
                *v = 7.25;
            }
        }
        klu.factorize(&csc).expect("refactor");
        klu.solve(&rhs, &mut x).expect("solve after refactor");
        csc.spmv(&x, &mut ax);
        for i in 0..n {
            assert!((ax[i] - rhs[i]).abs() < 1e-12);
        }
    }

    #[test]
    fn refactor_handles_structural_zero_becoming_nonzero_and_repivot() {
        // Matrix where an entry is structurally present but initially 0.0 during `factor`,
        // then becomes large during `refactor`, and also forces a pivot swap.
        let n = 4;
        let mut col_ptr = vec![0, 3, 6, 9, 12];
        let row_idx = vec![0, 1, 2, 0, 1, 3, 1, 2, 3, 0, 2, 3];
        let values = vec![
            10.0, 0.0, 1.0, // col 0 (A[1,0] is structural zero!)
            1.0, 8.0, 0.0, // col 1 (A[3,1] is structural zero!)
            2.0, 9.0, 1.0, // col 2
            0.0, 1.0, 7.0, // col 3 (A[0,3] is structural zero!)
        ];
        let diag_idx = vec![0, 4, 7, 11];
        let mut csc = CscMatrix {
            nrows: n,
            ncols: n,
            col_ptr: std::mem::take(&mut col_ptr),
            row_idx,
            values,
            diag_idx,
        };
        let mut klu = CircuitSparseLu::try_new(&csc).expect("symbolic");
        klu.factorize(&csc).expect("factor with structural zeros");

        // Now activate the structural zeros AND make diagonal [0,0] tiny to force re-pivoting!
        csc.values[0] = 1e-14; // tiny diagonal -> forces fallback to full factor_block
        csc.values[1] = 3.0;
        csc.values[5] = -2.5;
        csc.values[9] = 4.0;
        klu.factorize(&csc)
            .expect("refactor fallback to full factor");

        let rhs = vec![1.0, 2.0, -1.5, 3.0];
        let mut x = vec![0.0; n];
        klu.solve(&rhs, &mut x).expect("solve");
        let mut ax = vec![0.0; n];
        csc.spmv(&x, &mut ax);
        for i in 0..n {
            assert!(
                (ax[i] - rhs[i]).abs() < 1e-11,
                "row {i}: {} vs {}",
                ax[i],
                rhs[i]
            );
        }
    }

    #[test]
    fn grid_2d_amd_refactor_accuracy() {
        let g = 16;
        let n = g * g;
        let mut triplets: Vec<(usize, usize, f64)> = Vec::new();
        for r in 0..g {
            for c in 0..g {
                let u = r * g + c;
                let mut diag = 1.0 + 0.1 * ((u % 7) as f64);
                if c + 1 < g {
                    triplets.push((u, u + 1, -0.5));
                    triplets.push((u + 1, u, -0.5));
                    diag += 0.5;
                }
                if r + 1 < g {
                    triplets.push((u, u + g, -0.4));
                    triplets.push((u + g, u, -0.4));
                    diag += 0.4;
                }
                triplets.push((u, u, diag));
            }
        }
        let coords: Vec<(usize, usize)> = triplets.iter().map(|&(r, c, _)| (r, c)).collect();
        let mut csc = CscMatrix::from_pattern(n, n, &coords);
        for &(r, c, v) in &triplets {
            let idx = csc.find_value_index(r, c).expect("pattern slot");
            csc.values[idx] = v;
        }
        let mut klu = CircuitSparseLu::try_new(&csc).expect("2d grid symbolic");
        klu.factorize(&csc).expect("factor");
        let rhs: Vec<f64> = (0..n).map(|i| ((i as f64) * 0.37).sin()).collect();
        let mut x = vec![0.0; n];
        klu.solve(&rhs, &mut x).expect("solve");
        let mut ax = vec![0.0; n];
        csc.spmv(&x, &mut ax);
        for i in 0..n {
            assert!((ax[i] - rhs[i]).abs() < 1e-12);
        }
        // Second call exercises fast `refactor_block` path.
        let mut csc2 = csc.clone();
        for i in 0..n {
            csc2.values[csc2.diag_idx[i]] += 0.25 * ((i % 5) as f64);
        }
        klu.factorize(&csc2).expect("refactor");
        klu.solve(&rhs, &mut x).expect("solve 2");
        csc2.spmv(&x, &mut ax);
        for i in 0..n {
            assert!((ax[i] - rhs[i]).abs() < 1e-12);
        }
    }
}
