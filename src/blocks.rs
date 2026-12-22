//! 真实分块状态按文件位置排列。小文件逐块展示，大文件按相邻区间归组。
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Block {
    Pending,
    Saved,
    Mixed,
    Active,
    Retrying,
    Failed,
}

const MAX_CELLS: usize = 96;
type Counts = [usize; Block::Failed as usize + 1];

#[derive(Default)]
struct State {
    blocks: Vec<Block>,
    span: usize,
    // 每个显示格记录各状态的个数，重试结束时仍能还原同组其他块的状态。
    groups: Vec<Counts>,
}

#[derive(Default)]
pub struct BlockMap(Mutex<State>);

#[derive(Default, Clone)]
pub struct Snapshot {
    pub count: usize,
    pub done: usize,
    pub cells: Vec<Block>,
}

impl BlockMap {
    pub(crate) fn start(&self, n: usize, missing: Option<&[u64]>) {
        let initial = if missing.is_some() {
            Block::Saved
        } else {
            Block::Pending
        };
        let mut blocks = vec![initial; n];
        if let Some(indices) = missing {
            for &i in indices {
                blocks[i as usize] = Block::Pending;
            }
        }
        let span = n.div_ceil(MAX_CELLS).max(1);
        let mut groups = Vec::new();
        if span > 1 {
            groups.reserve(n.div_ceil(span));
            for group in blocks.chunks(span) {
                let saved = group.iter().filter(|&&b| b == Block::Saved).count();
                let mut counts = Counts::default();
                counts[Block::Saved as usize] = saved;
                counts[Block::Pending as usize] = group.len() - saved;
                groups.push(counts);
            }
        }
        *self.0.lock().unwrap() = State {
            blocks,
            span,
            groups,
        };
    }

    pub(crate) fn mark(&self, start: usize, count: usize, block: Block) {
        let mut state = self.0.lock().unwrap();
        let State {
            blocks,
            span,
            groups,
        } = &mut *state;
        let range = &mut blocks[start..start + count];
        if groups.is_empty() {
            range.fill(block);
            return;
        }
        for (offset, old) in range.iter_mut().enumerate() {
            if *old != block {
                let counts = &mut groups[(start + offset) / *span];
                counts[*old as usize] -= 1;
                counts[block as usize] += 1;
                *old = block;
            }
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut snapshot = Snapshot::default();
        self.snapshot_into(&mut snapshot);
        snapshot
    }

    /// 反复采样同一任务时复用显示格的分配。
    pub fn snapshot_into(&self, out: &mut Snapshot) {
        let state = self.0.lock().unwrap();
        out.count = state.blocks.len();
        out.cells.clear();
        // 小文件可直接复制，长文件刷新时只读至多 96 组，不再遍历整份位图。
        if state.groups.is_empty() {
            out.done = state.blocks.iter().filter(|&&b| b == Block::Saved).count();
            out.cells.extend_from_slice(&state.blocks);
            return;
        }
        out.done = 0;
        out.cells.reserve(state.groups.len());
        for counts in &state.groups {
            out.done += counts[Block::Saved as usize];
            out.cells.push(group_state(counts));
        }
    }
}

fn group_state(counts: &Counts) -> Block {
    for block in [Block::Failed, Block::Retrying, Block::Active, Block::Mixed] {
        if counts[block as usize] != 0 {
            return block;
        }
    }
    if counts[Block::Saved as usize] == 0 {
        Block::Pending
    } else if counts[Block::Pending as usize] == 0 {
        Block::Saved
    } else {
        Block::Mixed
    }
}
