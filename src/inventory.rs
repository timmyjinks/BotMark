//! What a bot carries, kept in sync from the server's inventory packets.

use pumpkin_data::tag;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::ser::{NetworkReadExt, ReadingError};
use pumpkin_util::version::JavaMinecraftVersion;

use crate::block_remap;
use crate::client::version;

/// Window 0 slots: crafting (0-4), armor (5-8), main (9-35), hotbar (36-44), offhand (45).
const SLOTS: usize = 46;
const HOTBAR_START: usize = 36;

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Stack {
    /// Item id in the numbering `pumpkin-data` uses.
    pub item: u16,
    pub count: u8,
}

#[derive(Clone)]
pub struct Inventory {
    slots: [Stack; SLOTS],
    /// The selected hotbar slot, 0-8.
    pub selected: usize,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            slots: [Stack::default(); SLOTS],
            selected: 0,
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

pub fn is_log_item(item: u16) -> bool {
    tag::Item::MINECRAFT_LOGS.1.contains(&item)
}

impl Inventory {
    /// Reads a `CONTAINER_SET_CONTENT` body. Only the player's own window (0) is kept.
    pub fn read_content(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let window = bytebuf.get_var_int()?.0;
        if window != 0 {
            return Ok(());
        }
        bytebuf.get_var_int()?; // state id
        let count = bytebuf.get_var_int()?.0;
        for slot in 0..count.max(0) as usize {
            let stack = read_stack(bytebuf)?;
            if let Some(entry) = self.slots.get_mut(slot) {
                *entry = stack;
            }
        }
        Ok(())
    }

    /// Reads a `CONTAINER_SET_SLOT` body.
    pub fn read_slot(&mut self, bytebuf: &mut &[u8]) -> Result<(), ReadingError> {
        let window = bytebuf.get_var_int()?.0;
        bytebuf.get_var_int()?; // state id
        let slot = bytebuf.get_i16_be()?;
        if window != 0 {
            return Ok(());
        }
        let stack = read_stack(bytebuf)?;
        if let Some(entry) = usize::try_from(slot).ok().and_then(|s| self.slots.get_mut(s)) {
            *entry = stack;
        }
        Ok(())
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

    /// The first hotbar slot (0-8) holding an item `matches` accepts.
    pub fn hotbar_slot(&self, matches: impl Fn(u16) -> bool) -> Option<usize> {
        (0..9).find(|&i| {
            let stack = self.slots[HOTBAR_START + i];
            stack.count > 0 && matches(stack.item)
        })
    }

    /// How many items `matches` accepts are in the hotbar, where the bot can hold them.
    pub fn hotbar_count(&self, matches: impl Fn(u16) -> bool) -> u32 {
        self.slots[HOTBAR_START..HOTBAR_START + 9]
            .iter()
            .filter(|stack| stack.count > 0 && matches(stack.item))
            .map(|stack| u32::from(stack.count))
            .sum()
    }

    #[cfg(test)]
    pub fn set_hotbar(&mut self, index: usize, stack: Stack) {
        self.slots[HOTBAR_START + index] = stack;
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
    }

    #[test]
    fn maps_v26_3_item_ids() {
        crate::client::speak_for_test(JavaMinecraftVersion::V_26_3);
        // oak_log was 163 in 26.3: a var int of two bytes
        let packet = [9, 1, 163 & 0x7F | 0x80, 163 >> 7, 0, 0];
        let mut inventory = Inventory::default();
        inventory.read_player_slot(&mut &packet[..]).unwrap();
        // Main inventory slot 9 isn't in the hotbar.
        assert_eq!(inventory.hotbar_count(is_log_item), 0);
        assert_eq!(inventory.slots[9].item, pumpkin_data::item::Item::OAK_LOG.id);
    }
}
