// Ported from cpp-baseline/src/storage/temporary_memory_manager.cpp and
// cpp-baseline/src/include/pintaildb/storage/temporary_memory_manager.hpp @ rust-port-baseline
//
//! How much of `memory_limit` each operator that can spill may keep in memory, among all those that
//! run at once in the instance, of all its connections. An operator registers a
//! [`TemporaryMemoryState`], says how much it would like to hold (its remaining size), and gets a
//! reservation: what it may hold before it spills. Reservations are spread over the states so that
//! spilling costs the least overall, as C++'s `ComputeReservation` does.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// `DEFAULT_BLOCK_ALLOC_SIZE`
const DEFAULT_BLOCK_ALLOC_SIZE: usize = 262_144;
/// `MINIMUM_RESERVATION_PER_STATE_PER_THREAD`
const MINIMUM_RESERVATION_PER_STATE_PER_THREAD: usize = 512 * DEFAULT_BLOCK_ALLOC_SIZE;
/// `MINIMUM_RESERVATION_MEMORY_LIMIT_DIVISOR`
const MINIMUM_RESERVATION_MEMORY_LIMIT_DIVISOR: usize = 16;
/// `MAXIMUM_MEMORY_LIMIT_RATIO`: what of the limit operators may hold together
pub const MAXIMUM_MEMORY_LIMIT_RATIO: f64 = 0.9;
/// `MAXIMUM_FREE_MEMORY_RATIO`: what of the memory left one state may take
const MAXIMUM_FREE_MEMORY_RATIO: f64 = 0.9;
/// `MINIMUM_REMAINING_STATE_RESERVATIONS`
const MINIMUM_REMAINING_STATE_RESERVATIONS: usize = 8;
/// `MAXIMUM_REMAINING_STATE_RESERVATIONS`
const MAXIMUM_REMAINING_STATE_RESERVATIONS: usize = 32;
/// `OPTIMIZATION_ITERATIONS_MULTIPLIER`
const OPTIMIZATION_ITERATIONS_MULTIPLIER: usize = 5;

/// What `UpdateConfiguration` reads of the instance when a state registers or asks again.
#[derive(Debug, Clone, Copy)]
pub struct TemporaryMemoryContext {
    /// `BufferManager::GetMaxMemory`
    pub max_memory: usize,
    /// `BufferManager::HasTemporaryDirectory`
    pub has_temporary_directory: bool,
    /// `TaskScheduler::NumberOfThreads`
    pub threads: usize,
    /// `ConnectionManager::GetConnectionCount`
    pub connections: usize,
    /// `BufferManager::GetOperatorMemoryLimit`: the max memory per query
    pub query_max_memory: usize,
}

/// `TemporaryMemoryManager`
#[derive(Debug, Default)]
pub struct TemporaryMemoryManager {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    /// `MAXIMUM_MEMORY_LIMIT_RATIO` of the limit
    memory_limit: usize,
    has_temporary_directory: bool,
    num_threads: usize,
    num_connections: usize,
    query_max_memory: usize,
    /// the sum of the reservations of the states
    reservation: usize,
    /// the sum of their remaining sizes
    remaining_size: usize,
    active_states: HashMap<u64, StateData>,
    next_id: u64,
}

#[derive(Debug, Clone, Copy)]
struct StateData {
    remaining_size: usize,
    minimum_reservation: usize,
    reservation: usize,
    materialization_penalty: usize,
}

/// `TemporaryMemoryState`: an operator's part of the memory. It unregisters when it goes.
#[derive(Debug)]
pub struct TemporaryMemoryState {
    manager: Arc<TemporaryMemoryManager>,
    id: u64,
}

impl Inner {
    fn update_configuration(&mut self, context: &TemporaryMemoryContext) {
        self.memory_limit = (MAXIMUM_MEMORY_LIMIT_RATIO * context.max_memory as f64) as usize;
        self.has_temporary_directory = context.has_temporary_directory;
        self.num_threads = context.threads.max(1);
        self.num_connections = context.connections.max(1);
        self.query_max_memory = context.query_max_memory;
    }

    /// `DefaultMinimumReservation`
    fn default_minimum_reservation(&self) -> usize {
        (self
            .num_threads
            .saturating_mul(MINIMUM_RESERVATION_PER_STATE_PER_THREAD))
        .min(self.memory_limit / MINIMUM_RESERVATION_MEMORY_LIMIT_DIVISOR)
    }

    fn state(&self, id: u64) -> StateData {
        self.active_states[&id]
    }

    fn set_remaining_size(&mut self, id: u64, size: usize) {
        let state = self.active_states.get_mut(&id).expect("an active state");
        self.remaining_size = self.remaining_size - state.remaining_size + size;
        state.remaining_size = size;
    }

    fn set_reservation(&mut self, id: u64, reservation: usize) {
        let state = self.active_states.get_mut(&id).expect("an active state");
        self.reservation = self.reservation - state.reservation + reservation;
        state.reservation = reservation;
    }

    /// `UpdateState`
    fn update_state(&mut self, context: &TemporaryMemoryContext, id: u64) {
        self.update_configuration(context);
        let state = self.state(id);
        // the lower bound is the minimum reservation, or the remaining size where that is less
        let lower_bound = state.minimum_reservation.min(state.remaining_size);
        let new_reservation = if state.remaining_size == 0 {
            // set to 0 to say the state is done, before it goes
            0
        } else if !self.has_temporary_directory {
            // nothing can be offloaded, so memory can't be limited: all of it
            state.remaining_size
        } else if self.reservation - state.reservation + lower_bound >= self.memory_limit {
            // overshot: the minimum
            lower_bound
        } else {
            // at most the remaining size, the max memory per query, and a part of the free memory
            let free_memory = self.memory_limit - (self.reservation - state.reservation);
            let upper_bound = state
                .remaining_size
                .min(self.query_max_memory)
                .min((MAXIMUM_FREE_MEMORY_RATIO * free_memory as f64) as usize)
                .min(free_memory);
            if lower_bound >= upper_bound {
                lower_bound
            } else if self.remaining_size > self.memory_limit {
                self.compute_reservation(id)
            } else {
                upper_bound
            }
        };
        self.set_reservation(id, new_reservation);
    }

    /// `ComputeInitialReservation`
    fn initial_reservation(state: &StateData) -> usize {
        state
            .minimum_reservation
            .max(state.reservation)
            .min(state.remaining_size)
            .max(1)
    }

    /// `ComputeDerivatives`: the cost takes the "throughput" (reservation / size) of each state; this is its
    /// derivative by each reservation.
    fn derivatives(states: &[StateData], reservations: &[usize], derivatives: &mut [f64]) {
        let n = states.len();
        let mut log_throughput_product = 0.0;
        let mut materialization_cost = 0.0;
        for (state, &reservation) in states.iter().zip(reservations) {
            let reservation = reservation as f64;
            let size = state.remaining_size.max(1) as f64;
            let penalty = state.materialization_penalty as f64;
            let throughput = reservation / size;
            log_throughput_product += throughput.ln();
            materialization_cost += penalty * (1.0 - throughput);
        }
        let n_f = n as f64;
        let throughput_geomean = (log_throughput_product / n_f).exp();
        let throughput_multiplier = 1.0 - throughput_geomean;
        let intermediate = -(throughput_geomean * materialization_cost) / n_f;
        for ((state, &reservation), derivative) in states.iter().zip(reservations).zip(derivatives.iter_mut()) {
            let size = state.remaining_size.max(1) as f64;
            let penalty = state.materialization_penalty as f64;
            *derivative = intermediate / reservation as f64 - penalty * throughput_multiplier / size;
        }
    }

    /// `ComputeReservation`: the reservation of state `id` when memory is spread over the states for the least cost.
    fn compute_reservation(&self, id: u64) -> usize {
        let mut state_index = None;
        let mut states = Vec::new();
        let mut reservations = Vec::new();
        let mut sum_of_initial = 0usize;
        // in id order, which is when they registered, so that the result does not depend on the map's order
        let mut ids: Vec<&u64> = self.active_states.keys().collect();
        ids.sort_unstable();
        for &state_id in ids {
            let state = &self.active_states[&state_id];
            let initial = Self::initial_reservation(state);
            sum_of_initial += initial;
            if state_id == id {
                state_index = Some(states.len());
            } else if initial >= state.remaining_size {
                continue;
            }
            states.push(*state);
            reservations.push(initial);
        }
        let state_index = state_index.expect("the state is active");
        let n = states.len();
        if sum_of_initial >= self.memory_limit {
            return reservations[state_index];
        }
        let free_memory = self.memory_limit - sum_of_initial;
        let mut derivatives = vec![f64::MAX; n];

        // spread the memory over the states in OPTIMIZATION_ITERATIONS steps
        let mut remaining_memory = free_memory;
        let iterations = OPTIMIZATION_ITERATIONS_MULTIPLIER * n;
        let mut step = 0;
        while step < iterations && remaining_memory > 0 {
            Self::derivatives(&states, &reservations, &mut derivatives);
            // the state of the lowest derivative that can take more
            let Some(min_index) = (0..n)
                .filter(|&i| reservations[i] < states[i].remaining_size)
                .min_by(|&a, &b| derivatives[a].total_cmp(&derivatives[b]))
            else {
                break;
            };
            let step_memory = remaining_memory.div_ceil(iterations - step);
            let room = states[min_index].remaining_size - reservations[min_index];
            let delta = step_memory.min(room);
            reservations[min_index] += delta;
            remaining_memory -= delta;
            // what the last step could not give out takes another step
            if step == iterations - 1 && delta < step_memory {
                continue;
            }
            step += 1;
        }

        // bound by MAXIMUM_FREE_MEMORY_RATIO of the free memory, giving to the states of the lowest derivative
        // (at their largest reservation) first, so that the order the states ask in matters less
        let max_reservations: Vec<usize> = states.iter().map(|s| s.remaining_size.saturating_sub(1)).collect();
        Self::derivatives(&states, &max_reservations, &mut derivatives);
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| derivatives[a].total_cmp(&derivatives[b]));
        let mut remaining_memory = free_memory;
        for index in order {
            let initial = Self::initial_reservation(&states[index]);
            let state_remaining = initial + remaining_memory;
            let other_states = self.num_connections.clamp(
                MINIMUM_REMAINING_STATE_RESERVATIONS,
                MAXIMUM_REMAINING_STATE_RESERVATIONS,
            );
            let upper_bound = ((MAXIMUM_FREE_MEMORY_RATIO * state_remaining as f64) as usize)
                .min(other_states * self.default_minimum_reservation());
            let reservation = reservations[index].min(upper_bound).max(initial);
            if index == state_index {
                return reservation;
            }
            remaining_memory = remaining_memory.saturating_sub(reservation - initial);
        }
        unreachable!("the state is among those ordered")
    }
}

impl TemporaryMemoryManager {
    /// `Register`: a state with the minimum reservation, as its remaining size too.
    pub fn register(self: &Arc<Self>, context: &TemporaryMemoryContext) -> TemporaryMemoryState {
        let mut inner = self.inner.lock();
        inner.update_configuration(context);
        let minimum = inner.default_minimum_reservation();
        let id = inner.next_id;
        inner.next_id += 1;
        inner.active_states.insert(
            id,
            StateData {
                remaining_size: 0,
                minimum_reservation: minimum,
                reservation: 0,
                materialization_penalty: 1,
            },
        );
        inner.set_remaining_size(id, minimum);
        inner.set_reservation(id, minimum);
        TemporaryMemoryState {
            manager: self.clone(),
            id,
        }
    }

    /// The sum of the reservations of the states, for tests and `Verify`.
    pub fn reservation(&self) -> usize {
        self.inner.lock().reservation
    }

    /// How many states are registered.
    pub fn active_states(&self) -> usize {
        self.inner.lock().active_states.len()
    }
}

impl TemporaryMemoryState {
    /// `SetRemainingSizeAndUpdateReservation`: the state would like to hold `size`; what it may hold follows.
    pub fn set_remaining_size_and_update_reservation(&self, context: &TemporaryMemoryContext, size: usize) {
        let mut inner = self.manager.inner.lock();
        inner.set_remaining_size(self.id, size.max(1));
        inner.update_state(context, self.id);
    }

    /// `SetRemainingSize`
    pub fn set_remaining_size(&self, size: usize) {
        self.manager.inner.lock().set_remaining_size(self.id, size);
    }

    /// `UpdateReservation`
    pub fn update_reservation(&self, context: &TemporaryMemoryContext) {
        self.manager.inner.lock().update_state(context, self.id);
    }

    /// `SetZero`: done, before it goes.
    pub fn set_zero(&self) {
        let mut inner = self.manager.inner.lock();
        inner.set_remaining_size(self.id, 0);
        inner.set_reservation(self.id, 0);
    }

    /// `SetMinimumReservation`
    pub fn set_minimum_reservation(&self, minimum: usize) {
        if let Some(state) = self.manager.inner.lock().active_states.get_mut(&self.id) {
            state.minimum_reservation = minimum;
        }
    }

    /// `SetMaterializationPenalty`
    pub fn set_materialization_penalty(&self, penalty: usize) {
        if let Some(state) = self.manager.inner.lock().active_states.get_mut(&self.id) {
            state.materialization_penalty = penalty;
        }
    }

    pub fn remaining_size(&self) -> usize {
        self.manager.inner.lock().state(self.id).remaining_size
    }

    pub fn minimum_reservation(&self) -> usize {
        self.manager.inner.lock().state(self.id).minimum_reservation
    }

    /// `GetReservation`: what the operator may hold before it spills.
    pub fn reservation(&self) -> usize {
        self.manager.inner.lock().state(self.id).reservation
    }
}

impl Drop for TemporaryMemoryState {
    /// `Unregister`
    fn drop(&mut self) {
        let mut inner = self.manager.inner.lock();
        inner.set_reservation(self.id, 0);
        inner.set_remaining_size(self.id, 0);
        inner.active_states.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: usize = 1 << 20;

    fn context(max_memory: usize, connections: usize) -> TemporaryMemoryContext {
        TemporaryMemoryContext {
            max_memory,
            has_temporary_directory: true,
            threads: 4,
            connections,
            query_max_memory: max_memory,
        }
    }

    #[test]
    fn one_state_gets_what_it_needs_while_it_fits() {
        let manager = Arc::new(TemporaryMemoryManager::default());
        let context = context(1000 * MB, 1);
        let state = manager.register(&context);
        // min(4 threads x 128 MiB, 900 MiB / 16)
        assert_eq!(state.reservation(), 900 * MB / 16);
        state.set_remaining_size_and_update_reservation(&context, 100 * MB);
        assert_eq!(state.reservation(), 100 * MB);
        // more than the limit: room for 8 minimum reservations of other states is left
        state.set_remaining_size_and_update_reservation(&context, 5000 * MB);
        assert_eq!(state.reservation(), 8 * (900 * MB / 16));
        drop(state);
        assert_eq!(manager.reservation(), 0);
        assert_eq!(manager.active_states(), 0);
    }

    #[test]
    fn states_share_the_limit() {
        let manager = Arc::new(TemporaryMemoryManager::default());
        let context = context(1000 * MB, 50);
        let states: Vec<_> = (0..10).map(|_| manager.register(&context)).collect();
        for state in &states {
            state.set_remaining_size_and_update_reservation(&context, 2000 * MB);
        }
        for state in &states {
            state.update_reservation(&context);
        }
        let total: usize = states.iter().map(TemporaryMemoryState::reservation).sum();
        // each gets at least its minimum, and together they stay near the operators' part of the limit
        assert!(states.iter().all(|s| s.reservation() >= s.minimum_reservation()));
        assert!(total <= 1000 * MB, "{total}");
    }

    #[test]
    fn without_a_temporary_directory_nothing_is_limited() {
        let manager = Arc::new(TemporaryMemoryManager::default());
        let mut context = context(100 * MB, 1);
        context.has_temporary_directory = false;
        let state = manager.register(&context);
        state.set_remaining_size_and_update_reservation(&context, 500 * MB);
        assert_eq!(state.reservation(), 500 * MB);
    }
}
