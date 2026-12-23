// https://solana.com/docs/core/transactions#transaction-size

use committor_interface::{
    consts::MAX_INSTRUCTION_DATA_SIZE, instruction::IX_WRITE_SIZE_WITHOUT_CHUNKS,
};
pub(crate) use solana_message::v1::MAX_TRANSACTION_SIZE as MAX_TRANSACTION_V1_WIRE_SIZE;

const BUDGET_SET_COMPUTE_UNIT_PRICE_BYTES: u16 = (1 + 8) * 8;
const BUDGET_SET_COMPUTE_UNIT_LIMIT_BYTES: u16 = (1 + 4) * 8;
/// The maximum size of a chunk that can be written as part of a single transaction
pub(crate) const MAX_WRITE_CHUNK_SIZE: u16 = MAX_INSTRUCTION_DATA_SIZE
    - IX_WRITE_SIZE_WITHOUT_CHUNKS
    - BUDGET_SET_COMPUTE_UNIT_PRICE_BYTES
    - BUDGET_SET_COMPUTE_UNIT_LIMIT_BYTES;
