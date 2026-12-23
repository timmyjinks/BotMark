//! What a bot carries and what container it has open, kept in sync from the server's
//! inventory packets.

#[cfg(test)]
use pumpkin_data::tag;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::ser::{NetworkReadExt, ReadingError};
use pumpkin_util::version::JavaMinecraftVersion;

use crate::block_remap;
use crate::client::version;

/// Window 0 slots: crafting result (0), crafting grid (1-4), armor (5-8), main (9-35),
/// hotbar (36-44), offhand (45).
const SLOTS: usize = 46;
pub const HOTBAR_START: usize = 36;
pub const MAIN_START: usize = 9;
/// Every container window ends with the player's main inventory and hotbar.
const PLAYER_SLOTS: usize = 36;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Stack {
    /// Item id in the numbering `pumpkin-data` uses.
    pub item: u16,
    pub count: u8,
}

impl Stack {
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// A container the server opened for us, like a chest or crafting table.
#[derive(Clone, Debug, Default)]
pub struct Window {
    pub id: i32,
    /// Whether the server sent its contents yet.
    pub loaded: bool,
    pub slots: Vec<Stack>,
    pub state_id: i32,
}

impl Window {
    /// How many slots belong to the container rather than to us.
    pub fn container_slots(&self) -> usize {
        self.slots.len().saturating_sub(PLAYER_SLOTS)
    }

    /// The window slot showing player inventory slot `slot` (window 0 numbering, 9-44).
    pub fn player_slot(&self, slot: usize) -> usize {
        self.container_slots() + slot - MAIN_START
    }
}

#[derive(Clone)]
pub struct Inventory {
    slots: [Stack; SLOTS],
    /// The selected hotbar slot, 0-8.
    pub selected: usize,
    /// The state id of window 0, which clicks must echo.
    pub state_id: i32,
    pub open: Option<Window>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            slots: [Stack::default(); SLOTS],
            selected: 0,
            state_id: 0,
            open: None,
        }
    }
}

fn read_stack(bytebuf: &mut &[u8]) -> Result<Stack, ReadingError> {
    let stack = ItemStackSerializer::read_with_version(bytebuf, &version())?;
    let stack = stack.0;
    let item = if version() < JavaMinecraftVersion::V_26_4 {
        block_remap::item_from_v26_3(stack.item.id)
    } else {
        stack.item.id
    };
    Ok(Stack {
        item,
        count: stack.item_count,
    })
}

#[cfg(test)]
fn is_log_item(item: u16) -> bool {
    tag::Item::MINECRAFT_LOGS.1.contains(&item)
}

impl Inventory {
    /// Reads a `CONTAINER_SET_CONTENT` body, for our inventory or the open container.
    pub fn read_content(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let window = bytebuf.get_var_int()?.0;
        let state_id = bytebuf.get_var_int()?.0;
        let count = bytebuf.get_var_int()?.0.max(0) as usize;
        let mut stacks = Vec::with_capacity(count);
        for _ in 0..count {
            stacks.push(read_stack(bytebuf)?);
        }
        if window == 0 {
            self.state_id = state_id;
            for (slot, stack) in stacks.into_iter().enumerate().take(SLOTS) {
                self.slots[slot] = stack;
            }
        } else if let Some(open) = self.open.as_mut().filter(|open| open.id == window) {
            open.state_id = state_id;
            open.slots = stacks;
            open.loaded = true;
            self.mirror_open_window();
        }
        Ok(())
    }

    /// Reads a `CONTAINER_SET_SLOT` body.
    pub fn read_slot(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let window = bytebuf.get_var_int()?.0;
        let state_id = bytebuf.get_var_int()?.0;
        let slot = bytebuf.get_i16_be()?;
        let stack = read_stack(bytebuf)?;
        let Ok(slot) = usize::try_from(slot) else {
            return Ok(());
        };
        if window == 0 {
            self.state_id = state_id;
            if let Some(entry) = self.slots.get_mut(slot) {
                *entry = stack;
            }
        } else if let Some(open) = self.open.as_mut().filter(|open| open.id == window) {
            open.state_id = state_id;
            if let Some(entry) = open.slots.get_mut(slot) {
                *entry = stack;
            }
            self.mirror_open_window();
        }
        Ok(())
    }

    /// The player part of an open window is our inventory, so keep the two in step.
    fn mirror_open_window(&mut self) {
        let Some(open) = &self.open else {
            return;
        };
        if open.slots.len() < PLAYER_SLOTS {
            return;
        }
        for slot in MAIN_START..HOTBAR_START + 9 {
            self.slots[slot] = open.slots[open.player_slot(slot)];
        }
    }

    /// Reads a `SET_PLAYER_INVENTORY` body, whose slots count the hotbar first.
    pub fn read_player_slot(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let index = bytebuf.get_var_int()?.0;
        let stack = read_stack(bytebuf)?;
        let slot = match index {
            0..=8 => HOTBAR_START + index as usize,
            9..=35 => index as usize,
            36..=39 => 8 - (index as usize - 36),
            40 => 45,
            _ => return Ok(()),
        };
        self.slots[slot] = stack;
        Ok(())
    }

    /// Reads an `OPEN_SCREEN` body.
    pub fn read_open_screen(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let id = bytebuf.get_var_int()?.0;
        self.open = Some(Window {
            id,
            ..Window::default()
        });
        Ok(())
    }

    pub fn slot(&self, slot: usize) -> Stack {
        self.slots[slot]
    }

    /// The first hotbar slot (0-8) holding an item `matches` accepts.
    pub fn hotbar_slot(&self, matches: impl Fn(u16) -> bool) -> Option<usize> {
        (0..9).find(|&i| {
            let stack = self.slots[HOTBAR_START + i];
            stack.count > 0 && matches(stack.item)
        })
    }

    /// How many items `matches` accepts are in the hotbar, where the bot can hold them.
    #[cfg(test)]
    pub fn hotbar_count(&self, matches: impl Fn(u16) -> bool) -> u32 {
        self.slots[HOTBAR_START..HOTBAR_START + 9]
            .iter()
            .filter(|stack| stack.count > 0 && matches(stack.item))
            .map(|stack| u32::from(stack.count))
            .sum()
    }

    /// Main inventory and hotbar slots (window 0 numbering) holding items `matches` accepts.
    pub fn slots_with(&self, matches: impl Fn(u16) -> bool) -> Vec<usize> {
        (MAIN_START..HOTBAR_START + 9)
            .filter(|&slot| {
                let stack = self.slots[slot];
                stack.count > 0 && matches(stack.item)
            })
            .collect()
    }

    /// How many items `matches` accepts we carry anywhere.
    pub fn count(&self, matches: impl Fn(u16) -> bool) -> u32 {
        self.slots_with(matches)
            .into_iter()
            .map(|slot| u32::from(self.slots[slot].count))
            .sum()
    }

    pub fn free_slots(&self) -> usize {
        (MAIN_START..HOTBAR_START + 9)
            .filter(|&slot| self.slots[slot].is_empty())
            .count()
    }

    /// The best item to hold for `score`, which is higher for better items. Returns the
    /// window 0 slot, which may be outside the hotbar.
    pub fn best(&self, score: impl Fn(u16) -> f32) -> Option<(usize, f32)> {
        (MAIN_START..HOTBAR_START + 9)
            .filter(|&slot| !self.slots[slot].is_empty())
            .map(|slot| (slot, score(self.slots[slot].item)))
            .max_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))
    }

    pub fn held(&self) -> Stack {
        self.slots[HOTBAR_START + self.selected]
    }

    #[cfg(test)]
    pub fn set_hotbar(&mut self, index: usize, stack: Stack) {
        self.slots[HOTBAR_START + index] = stack;
    }

    #[cfg(test)]
    pub fn set_slot(&mut self, slot: usize, stack: Stack) {
        self.slots[slot] = stack;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_player_inventory_slots() {
        crate::client::speak_for_test(JavaMinecraftVersion::V_26_4_1);
        let oak_log = pumpkin_data::item::Item::OAK_LOG.id;
        let mut packet = vec![2]; // hotbar slot 2
        packet.extend([5, (oak_log & 0x7F) as u8 | 0x80, (oak_log >> 7) as u8, 0, 0]);
        let mut inventory = Inventory::default();
        inventory.read_player_slot(&mut &packet[..]).unwrap();
        assert_eq!(inventory.hotbar_slot(is_log_item), Some(2));
        assert_eq!(inventory.hotbar_count(is_log_item), 5);
        assert_eq!(inventory.count(is_log_item), 5);
    }

    #[test]
    fn maps_v26_3_item_ids() {
        crate::client::speak_for_test(JavaMinecraftVersion::V_26_3);
        // oak_log was 163 in 26.3: a var int of two bytes
        let packet = [9, 1, 163 & 0x7F | 0x80, 163 >> 7, 0, 0];
        let mut inventory = Inventory::default();
        inventory.read_player_slot(&mut &packet[..]).unwrap();
        // Main inventory slot 9 isn't in the hotbar, but we still carry it.
        assert_eq!(inventory.hotbar_count(is_log_item), 0);
        assert_eq!(inventory.count(is_log_item), 1);
        assert_eq!(inventory.slots[9].item, pumpkin_data::item::Item::OAK_LOG.id);
    }

    #[test]
    fn mirrors_an_open_chest_into_the_inventory() {
        crate::client::speak_for_test(JavaMinecraftVersion::V_26_4_1);
        let mut inventory = Inventory::default();
        inventory.read_open_screen(&mut &[3, 2][..]).unwrap();
        // 27 chest slots and 36 of ours, all empty but the first hotbar slot.
        let mut packet = vec![3, 7, 63];
        for slot in 0..63 {
            if slot == 27 + 27 {
                packet.extend([2, 1, 0, 0]); // two stone
            } else {
                packet.push(0);
            }
        }
        packet.push(0); // carried
        inventory.read_content(&mut &packet[..]).unwrap();
        let open = inventory.open.as_ref().unwrap();
        assert_eq!((open.container_slots(), open.state_id), (27, 7));
        assert_eq!(open.player_slot(HOTBAR_START), 54);
        assert_eq!(inventory.slot(HOTBAR_START), Stack { item: 1, count: 2 });
    }
}
