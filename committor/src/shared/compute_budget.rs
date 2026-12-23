use solana_compute_budget::compute_budget_limits::ComputeBudgetLimits;
use solana_message::v1::TransactionConfig;

#[derive(Debug, Clone)]
pub struct BufferWithReallocBudget {
    base_budget: u32,
    per_realloc_ix: u32,
    compute_unit_price: u64,
}

impl BufferWithReallocBudget {
    fn total_budget(&self, realloc_ixs_count: u32) -> u32 {
        self.base_budget + (self.per_realloc_ix * realloc_ixs_count)
    }

    pub fn config(&self, realloc_ixs_count: usize) -> TransactionConfig {
        let realloc_ixs_count = u32::try_from(realloc_ixs_count).unwrap_or(u32::MAX);

        transaction_config(
            self.total_budget(realloc_ixs_count),
            self.compute_unit_price,
        )
    }
}

#[derive(Debug, Clone)]
pub struct BufferWriteChunkBudget {
    base_budget: u32,
    per_byte: usize,
    compute_unit_price: u64,
}

impl BufferWriteChunkBudget {
    fn total_budget(&self, bytes_count: usize) -> u32 {
        u32::try_from(self.per_byte.checked_mul(bytes_count).unwrap_or(u32::MAX as usize))
            .unwrap_or(u32::MAX)
            .saturating_add(self.base_budget)
    }

    pub fn config(&self, bytes_count: usize) -> TransactionConfig {
        transaction_config(self.total_budget(bytes_count), self.compute_unit_price)
    }
}

#[derive(Debug, Clone)]
pub struct ComputeBudgetConfig {
    pub compute_unit_price: u64,
    pub buffer_init: BufferWithReallocBudget,
    pub buffer_realloc: BufferWithReallocBudget,
    pub buffer_write: BufferWriteChunkBudget,
}

impl ComputeBudgetConfig {
    pub fn new(compute_unit_price: u64) -> Self {
        Self {
            compute_unit_price,
            buffer_init: BufferWithReallocBudget {
                base_budget: 12_000,
                per_realloc_ix: 6_000,
                compute_unit_price: 1_000_000,
            },
            buffer_realloc: BufferWithReallocBudget {
                base_budget: 12_000,
                per_realloc_ix: 6_000,
                compute_unit_price: 1_000_000,
            },
            buffer_write: BufferWriteChunkBudget {
                base_budget: 10_000,
                per_byte: 3,
                compute_unit_price: 1_000_000,
            },
        }
    }
}

pub(crate) fn transaction_config(compute_units: u32, compute_unit_price: u64) -> TransactionConfig {
    let limits = ComputeBudgetLimits {
        compute_unit_limit: compute_units,
        compute_unit_price,
        ..ComputeBudgetLimits::default()
    };
    // Task estimates don't know actual base-chain account or program sizes.
    // Use the runtime default explicitly; omitting the v1 limit means zero.
    // TODO: Use a better estimate of loaded account and program data, with
    // headroom, instead of the maximum to reduce scheduler cost.
    TransactionConfig::empty()
        .with_priority_fee(limits.get_prioritization_fee())
        .with_compute_unit_limit(compute_units)
        .with_loaded_accounts_data_size_limit(limits.loaded_accounts_bytes.get())
}
