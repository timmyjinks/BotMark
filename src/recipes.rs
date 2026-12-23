//! The crafting recipes colony bots know, shaped like vanilla's so the server's crafting grid
//! accepts them, and the item groups they and the buildings use.

use pumpkin_data::item::Item;
use pumpkin_data::tag;

fn id(name: &str) -> u16 {
    Item::from_registry_key(name)
        .unwrap_or_else(|| panic!("unknown item {name}"))
        .id
}

fn name(item: u16) -> &'static str {
    Item::from_id(item).map_or("air", |item| item.registry_key)
}

/// A kind of item a recipe, building or bot asks for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Material {
    Log,
    Planks,
    Stick,
    Cobblestone,
    WoodenStairs,
    WoodenDoor,
    CraftingTable,
    Chest,
    Axe,
    Pickaxe,
    Hoe,
    Shovel,
    Seeds,
    Wheat,
    Bread,
    Sapling,
    FishingRod,
    String,
    /// Cod or salmon, raw or cooked.
    Fish,
    Fence,
}

impl Material {
    pub fn matches(self, item: u16) -> bool {
        match self {
            Self::Log => tag::Item::MINECRAFT_LOGS.1.contains(&item),
            Self::Planks => tag::Item::MINECRAFT_PLANKS.1.contains(&item),
            Self::Stick => item == Item::STICK.id,
            Self::Cobblestone => item == Item::COBBLESTONE.id,
            Self::WoodenStairs => tag::Item::MINECRAFT_WOODEN_STAIRS.1.contains(&item),
            Self::WoodenDoor => tag::Item::MINECRAFT_WOODEN_DOORS.1.contains(&item),
            Self::CraftingTable => item == Item::CRAFTING_TABLE.id,
            Self::Chest => item == Item::CHEST.id,
            Self::Axe => item == Item::WOODEN_AXE.id || item == Item::STONE_AXE.id,
            Self::Pickaxe => item == Item::WOODEN_PICKAXE.id || item == Item::STONE_PICKAXE.id,
            Self::Hoe => item == Item::WOODEN_HOE.id || item == Item::STONE_HOE.id,
            Self::Shovel => item == Item::WOODEN_SHOVEL.id || item == Item::STONE_SHOVEL.id,
            Self::Seeds => item == Item::WHEAT_SEEDS.id,
            Self::Wheat => item == Item::WHEAT.id,
            Self::Bread => item == Item::BREAD.id,
            Self::Sapling => tag::Item::MINECRAFT_SAPLINGS.1.contains(&item),
            Self::FishingRod => item == Item::FISHING_ROD.id,
            Self::String => item == Item::STRING.id,
            Self::Fish => [
                Item::COD.id,
                Item::SALMON.id,
                Item::COOKED_COD.id,
                Item::COOKED_SALMON.id,
            ]
            .contains(&item),
            Self::Fence => {
                let key = name(item);
                key.ends_with("_fence") && !key.contains("nether_brick")
            }
        }
    }

    /// Whether a bot can eat it.
    pub fn is_food(item: u16) -> bool {
        Self::Bread.matches(item) || Self::Fish.matches(item) || item == Item::APPLE.id
    }
}

/// What a crafting grid cell needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ingredient {
    /// Any item of a material.
    Any(Material),
    /// This exact item, e.g. the planks of the wood the recipe is being made from.
    Item(u16),
}

impl Ingredient {
    pub fn matches(self, item: u16) -> bool {
        match self {
            Self::Any(material) => material.matches(item),
            Self::Item(wanted) => item == wanted,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Recipe {
    /// Rows of cells, top first. A 2x2 recipe fits the inventory's own grid.
    pub grid: Vec<Vec<Option<Ingredient>>>,
    pub result: u16,
    pub count: u8,
}

impl Recipe {
    pub fn fits_inventory_grid(&self) -> bool {
        self.grid.len() <= 2 && self.grid.iter().all(|row| row.len() <= 2)
    }

    /// How many of each ingredient one craft takes.
    pub fn ingredients(&self) -> Vec<(Ingredient, u32)> {
        let mut counts: Vec<(Ingredient, u32)> = Vec::new();
        for ingredient in self.grid.iter().flatten().flatten() {
            match counts.iter_mut().find(|(i, _)| i == ingredient) {
                Some((_, n)) => *n += 1,
                None => counts.push((*ingredient, 1)),
            }
        }
        counts
    }
}

fn shape(rows: &[&str], key: impl Fn(char) -> Ingredient) -> Vec<Vec<Option<Ingredient>>> {
    rows.iter()
        .map(|row| {
            row.chars()
                .map(|c| (c != ' ').then(|| key(c)))
                .collect()
        })
        .collect()
}

/// The wood a log, planks, stairs or door is made of, e.g. `oak` or `crimson`.
fn wood_of(item: u16) -> Option<&'static str> {
    let name = name(item);
    ["_planks", "_log", "_wood", "_stem", "_hyphae", "_stairs", "_door"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .map(|wood| wood.strip_prefix("stripped_").unwrap_or(wood))
}

/// Planks from one log, of the same wood.
pub fn planks(log: u16) -> Option<Recipe> {
    let wood = wood_of(log)?;
    let planks = Item::from_registry_key(&format!("{wood}_planks"))?.id;
    Some(Recipe {
        grid: vec![vec![Some(Ingredient::Item(log))]],
        result: planks,
        count: 4,
    })
}

pub fn sticks() -> Recipe {
    Recipe {
        grid: shape(&["P", "P"], |_| Ingredient::Any(Material::Planks)),
        result: id("stick"),
        count: 4,
    }
}

pub fn crafting_table() -> Recipe {
    Recipe {
        grid: shape(&["PP", "PP"], |_| Ingredient::Any(Material::Planks)),
        result: id("crafting_table"),
        count: 1,
    }
}

pub fn chest() -> Recipe {
    Recipe {
        grid: shape(&["PPP", "P P", "PPP"], |_| Ingredient::Any(Material::Planks)),
        result: id("chest"),
        count: 1,
    }
}

/// Stairs or a door from planks of one wood, which vanilla requires.
pub fn stairs(planks: u16) -> Option<Recipe> {
    let wood = wood_of(planks)?;
    Some(Recipe {
        grid: shape(&["P  ", "PP ", "PPP"], |_| Ingredient::Item(planks)),
        result: Item::from_registry_key(&format!("{wood}_stairs"))?.id,
        count: 4,
    })
}

pub fn door(planks: u16) -> Option<Recipe> {
    let wood = wood_of(planks)?;
    Some(Recipe {
        grid: shape(&["PP", "PP", "PP"], |_| Ingredient::Item(planks)),
        result: Item::from_registry_key(&format!("{wood}_door"))?.id,
        count: 3,
    })
}

/// Three fences from planks of one wood and sticks.
pub fn fence(planks: u16) -> Option<Recipe> {
    let wood = wood_of(planks)?;
    Some(Recipe {
        grid: shape(&["PSP", "PSP"], |c| {
            if c == 'S' {
                Ingredient::Any(Material::Stick)
            } else {
                Ingredient::Item(planks)
            }
        }),
        result: Item::from_registry_key(&format!("{wood}_fence"))?.id,
        count: 3,
    })
}

pub fn bread() -> Recipe {
    Recipe {
        grid: shape(&["WWW"], |_| Ingredient::Any(Material::Wheat)),
        result: id("bread"),
        count: 1,
    }
}

/// A fishing rod: sticks and string, on the 3x3 grid.
pub fn fishing_rod() -> Recipe {
    Recipe {
        grid: shape(&["  S", " ST", "S T"], |c| {
            if c == 'S' {
                Ingredient::Any(Material::Stick)
            } else {
                Ingredient::Any(Material::String)
            }
        }),
        result: id("fishing_rod"),
        count: 1,
    }
}

/// A tool from planks, or from cobblestone for the stone version.
pub fn tool(tool: Material, stone: bool) -> Option<Recipe> {
    let (head, rows): (&str, &[&str]) = match tool {
        Material::Pickaxe => ("pickaxe", &["HHH", " S ", " S "]),
        Material::Axe => ("axe", &["HH", "HS", " S"]),
        Material::Hoe => ("hoe", &["HH", " S", " S"]),
        Material::Shovel => ("shovel", &["H", "S", "S"]),
        _ => return None,
    };
    let head_material = if stone {
        Material::Cobblestone
    } else {
        Material::Planks
    };
    Some(Recipe {
        grid: shape(rows, |c| {
            if c == 'S' {
                Ingredient::Any(Material::Stick)
            } else {
                Ingredient::Any(head_material)
            }
        }),
        result: id(&format!("{}_{head}", if stone { "stone" } else { "wooden" })),
        count: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_planks_stairs_and_doors_of_the_same_wood() {
        let birch_log = Item::BIRCH_LOG.id;
        let planks_recipe = planks(birch_log).unwrap();
        assert_eq!(planks_recipe.result, Item::BIRCH_PLANKS.id);
        let stairs_recipe = stairs(Item::BIRCH_PLANKS.id).unwrap();
        assert_eq!(stairs_recipe.result, Item::BIRCH_STAIRS.id);
        assert_eq!(stairs_recipe.ingredients(), vec![(Ingredient::Item(Item::BIRCH_PLANKS.id), 6)]);
        assert_eq!(door(Item::BIRCH_PLANKS.id).unwrap().result, Item::BIRCH_DOOR.id);
        assert_eq!(planks(Item::STRIPPED_OAK_LOG.id).unwrap().result, Item::OAK_PLANKS.id);
        assert_eq!(planks(Item::CRIMSON_STEM.id).unwrap().result, Item::CRIMSON_PLANKS.id);
    }

    #[test]
    fn fishing_rod_takes_three_sticks_and_two_string() {
        let rod = fishing_rod();
        assert_eq!(rod.result, Item::FISHING_ROD.id);
        assert!(!rod.fits_inventory_grid());
        assert_eq!(
            rod.ingredients(),
            vec![
                (Ingredient::Any(Material::Stick), 3),
                (Ingredient::Any(Material::String), 2)
            ]
        );
        assert!(rod.grid[0][0].is_none() && rod.grid[0][2].is_some());
        assert!(Material::Fish.matches(Item::COOKED_SALMON.id));
        assert!(Material::is_food(Item::COD.id));
    }

    #[test]
    fn fences_come_three_at_a_time_from_one_wood() {
        let recipe = fence(Item::BIRCH_PLANKS.id).unwrap();
        assert_eq!((recipe.result, recipe.count), (Item::BIRCH_FENCE.id, 3));
        assert_eq!(
            recipe.ingredients(),
            vec![
                (Ingredient::Item(Item::BIRCH_PLANKS.id), 4),
                (Ingredient::Any(Material::Stick), 2)
            ]
        );
        assert!(!recipe.fits_inventory_grid());
        assert!(Material::Fence.matches(Item::OAK_FENCE.id));
        assert!(!Material::Fence.matches(Item::OAK_FENCE_GATE.id));
    }

    #[test]
    fn tools_and_grids() {
        let pickaxe = tool(Material::Pickaxe, true).unwrap();
        assert_eq!(pickaxe.result, Item::STONE_PICKAXE.id);
        assert!(!pickaxe.fits_inventory_grid());
        assert_eq!(
            pickaxe.ingredients(),
            vec![
                (Ingredient::Any(Material::Cobblestone), 3),
                (Ingredient::Any(Material::Stick), 2)
            ]
        );
        assert!(crafting_table().fits_inventory_grid());
        assert!(sticks().fits_inventory_grid());
        assert!(Material::Axe.matches(Item::STONE_AXE.id));
        assert!(Material::WoodenStairs.matches(Item::SPRUCE_STAIRS.id));
    }
}
