use super::*;
use cranelift_codegen::ir::{BlockArg, BlockCall};

/// Remove block parameters that no instruction can observe.
///
/// Cranelift's SSA builder keeps a variable live until its next definition even
/// when that value is only forwarded between blocks. Large loops with many
/// short-lived locals can therefore accumulate dead parameter cycles that the
/// normal optimizer does not remove. Compute liveness over block parameters,
/// drop unused parameters, and rebuild every branch that targets an edited
/// block.
pub(super) fn eliminate_dead_block_params(func: &mut ir::Function) {
    func.dfg.resolve_all_aliases();

    let entry = func.layout.entry_block();
    let all_blocks: Vec<Block> = func.layout.blocks().collect();
    let mut reachable = HashSet::new();
    let mut pending = entry.into_iter().collect::<Vec<_>>();
    while let Some(block) = pending.pop() {
        if !reachable.insert(block) {
            continue;
        }
        let instructions = func.layout.block_insts(block).collect::<Vec<_>>();
        for instruction in instructions {
            for destination in func.dfg.insts[instruction]
                .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables)
            {
                pending.push(destination.block(&func.dfg.value_lists));
            }
        }
    }
    let blocks: Vec<Block> = all_blocks
        .iter()
        .copied()
        .filter(|block| reachable.contains(block))
        .collect();
    let mut parameters = HashMap::new();
    let mut removable = HashSet::new();
    for &block in &all_blocks {
        let params = func.dfg.block_params(block).to_vec();
        if Some(block) != entry && reachable.contains(&block) {
            removable.extend(params.iter().copied());
        }
        parameters.insert(block, params);
    }

    // A parameter is observable when it reaches an ordinary instruction
    // operand. Uses as branch arguments are handled by the fixed-point below,
    // because forwarding a dead value does not make it live.
    let mut live = HashSet::new();
    for &block in &all_blocks {
        let instructions = func.layout.block_insts(block).collect::<Vec<_>>();
        for instruction in instructions {
            for &argument in func.dfg.inst_args(instruction) {
                if removable.contains(&argument) {
                    live.insert(argument);
                }
            }
        }
    }

    loop {
        let mut changed = false;
        for &block in &blocks {
            let instructions = func.layout.block_insts(block).collect::<Vec<_>>();
            for instruction in instructions {
                let destinations = func.dfg.insts[instruction]
                    .branch_destination(&func.dfg.jump_tables, &func.dfg.exception_tables);
                for destination in destinations {
                    let target = destination.block(&func.dfg.value_lists);
                    let target_is_entry = Some(target) == entry;
                    let target_params = &parameters[&target];
                    for (argument, parameter) in destination
                        .args(&func.dfg.value_lists)
                        .zip(target_params.iter())
                    {
                        let Some(value) = argument.as_value() else {
                            continue;
                        };
                        if removable.contains(&value)
                            && (target_is_entry || live.contains(parameter))
                            && live.insert(value)
                        {
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut modified = HashSet::new();
    for &block in &blocks {
        if Some(block) == entry {
            continue;
        }
        let params = &parameters[&block];
        if params.iter().any(|parameter| !live.contains(parameter)) {
            modified.insert(block);
            for parameter in params.iter().rev() {
                if !live.contains(parameter) {
                    func.dfg.remove_block_param(*parameter);
                }
            }
        }
    }
    if modified.is_empty() {
        return;
    }

    // Rewrite branches from every block, including unreachable ones: the
    // verifier still checks their argument counts, and an unreachable block may
    // jump to a reachable target whose parameter list just changed.
    for &block in &all_blocks {
        let instructions = func.layout.block_insts(block).collect::<Vec<_>>();
        for instruction in instructions {
            let dfg = &mut func.dfg;
            let destinations = dfg.insts[instruction]
                .branch_destination_mut(&mut dfg.jump_tables, &mut dfg.exception_tables);
            for destination in destinations {
                let target = destination.block(&dfg.value_lists);
                if !modified.contains(&target) {
                    continue;
                }
                let target_params = &parameters[&target];
                let kept = destination
                    .args(&dfg.value_lists)
                    .zip(target_params.iter())
                    .filter_map(|(argument, parameter)| {
                        live.contains(parameter).then_some(argument)
                    })
                    .collect::<Vec<BlockArg>>();
                *destination = BlockCall::new(target, kept, &mut dfg.value_lists);
            }
        }
    }
}
