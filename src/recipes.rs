//! The crafting recipes colony bots know, shaped like vanilla's so the server's crafting grid
//! accepts them, and the item groups they and the buildings use.

use pumpkin_data::data_component_impl::CookingFuelImpl;
use pumpkin_data::item::Item;
use pumpkin_data::item_stack::ItemStack;
use pumpkin_data::{Block, BlockStateId, tag};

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
    /// Cod or salmon, raw or cooked.
    Fish,
    Fence,
    Coal,
    /// What the furnace makes of logs: burns and lights torches like coal.
    Charcoal,
    RawIron,
    IronIngot,
    RawCopper,
    CopperIngot,
    RawGold,
    GoldIngot,
    Redstone,
    Lapis,
    Diamond,
    Emerald,
    Torch,
    Furnace,
    Bucket,
    WaterBucket,
    Dirt,
    IronDoor,
    /// A pickaxe good enough for iron and copper ore: stone or better.
    StonePickaxe,
    /// A pickaxe good enough for gold, redstone and diamonds: iron or better.
    IronPickaxe,
    IronAxe,
    IronShovel,
    IronHoe,
}

/// The wood a building is made of, by name: `oak`, `birch`, `crimson`.
pub type Wood = &'static str;

/// The wood a building uses when it has the choice.
pub const PREFERRED_WOOD: Wood = "oak";

impl Material {
    /// Whether this comes in one wood or another, so a building's blocks of it must match.
    pub fn is_wood(self) -> bool {
        matches!(self, Self::Log | Self::Planks | Self::WoodenStairs | Self::WoodenDoor | Self::Fence)
    }

    /// The item of this made of `wood`: `oak_log` for logs of oak. `None` if it isn't made of
    /// wood, or doesn't come in that wood.
    pub fn of_wood(self, wood: Wood) -> Option<u16> {
        let key = |suffix: &str| Item::from_registry_key(&format!("{wood}_{suffix}")).map(|i| i.id);
        match self {
            Self::Log => key("log").or_else(|| key("stem")),
            Self::Planks => key("planks"),
            Self::WoodenStairs => key("stairs"),
            Self::WoodenDoor => key("door"),
            Self::Fence => key("fence"),
            _ => None,
        }
    }

    /// Like `matches`, and when `wood` is given and this comes in woods, exactly the item of
    /// that wood: plain logs, not stripped ones or bark.
    pub fn matches_wood(self, item: u16, wood: Option<Wood>) -> bool {
        match wood.filter(|_| self.is_wood()) {
            Some(wood) => self.of_wood(wood) == Some(item),
            None => self.matches(item),
        }
    }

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
            // Tools of any make: the better ones count too.
            Self::Axe => tag::Item::MINECRAFT_AXES.1.contains(&item),
            Self::Pickaxe => tag::Item::MINECRAFT_PICKAXES.1.contains(&item),
            Self::Hoe => tag::Item::MINECRAFT_HOES.1.contains(&item),
            Self::Shovel => tag::Item::MINECRAFT_SHOVELS.1.contains(&item),
            Self::StonePickaxe => Self::Pickaxe.matches(item) && tier(item) >= 1,
            Self::IronPickaxe => Self::Pickaxe.matches(item) && tier(item) >= 2,
            Self::IronAxe => Self::Axe.matches(item) && tier(item) >= 2,
            Self::IronShovel => Self::Shovel.matches(item) && tier(item) >= 2,
            Self::IronHoe => Self::Hoe.matches(item) && tier(item) >= 2,
            Self::Seeds => item == Item::WHEAT_SEEDS.id,
            Self::Wheat => item == Item::WHEAT.id,
            Self::Bread => item == Item::BREAD.id,
            Self::Sapling => tag::Item::MINECRAFT_SAPLINGS.1.contains(&item),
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
            Self::Coal => item == Item::COAL.id,
            Self::Charcoal => item == Item::CHARCOAL.id,
            Self::RawIron => item == Item::RAW_IRON.id,
            Self::IronIngot => item == Item::IRON_INGOT.id,
            Self::RawCopper => item == Item::RAW_COPPER.id,
            Self::CopperIngot => item == Item::COPPER_INGOT.id,
            Self::RawGold => item == Item::RAW_GOLD.id,
            Self::GoldIngot => item == Item::GOLD_INGOT.id,
            Self::Redstone => item == Item::REDSTONE.id,
            Self::Lapis => item == Item::LAPIS_LAZULI.id,
            Self::Diamond => item == Item::DIAMOND.id,
            Self::Emerald => item == Item::EMERALD.id,
            Self::Torch => item == Item::TORCH.id,
            Self::Furnace => item == Item::FURNACE.id,
            Self::Bucket => item == Item::BUCKET.id,
            Self::WaterBucket => item == Item::WATER_BUCKET.id,
            Self::Dirt => item == Item::DIRT.id,
            Self::IronDoor => item == Item::IRON_DOOR.id,
        }
    }

    /// The kind of tool this is, whatever its make: an iron pickaxe is a pickaxe. `None` for
    /// what isn't a tool.
    pub fn tool_kind(self) -> Option<Self> {
        match self {
            Self::Axe | Self::IronAxe => Some(Self::Axe),
            Self::Pickaxe | Self::StonePickaxe | Self::IronPickaxe => Some(Self::Pickaxe),
            Self::Hoe | Self::IronHoe => Some(Self::Hoe),
            Self::Shovel | Self::IronShovel => Some(Self::Shovel),
            _ => None,
        }
    }

    /// The iron make of a kind of tool, which bots ask for once the town has iron.
    pub fn iron(self) -> Option<Self> {
        match self.tool_kind()? {
            Self::Axe => Some(Self::IronAxe),
            Self::Pickaxe => Some(Self::IronPickaxe),
            Self::Hoe => Some(Self::IronHoe),
            _ => Some(Self::IronShovel),
        }
    }

    /// The material in plain words, like `iron ingot`.
    pub fn label(self) -> String {
        let mut label = String::new();
        for (i, c) in format!("{self:?}").chars().enumerate() {
            if c.is_uppercase() && i > 0 {
                label.push(' ');
            }
            label.push(c.to_ascii_lowercase());
        }
        label
    }

    /// Whether `item` is a tool of any kind or make.
    pub fn is_tool(item: u16) -> bool {
        [Self::Axe, Self::Pickaxe, Self::Hoe, Self::Shovel].iter().any(|m| m.matches(item))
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
pub fn wood_of(item: u16) -> Option<Wood> {
    wood_of_name(name(item))
}

/// The wood an item or block of this name is made of: `oak` for `oak_stairs`.
pub fn wood_of_name(name: &'static str) -> Option<Wood> {
    ["_planks", "_log", "_wood", "_stem", "_hyphae", "_stairs", "_door", "_fence"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .map(|wood| wood.strip_prefix("stripped_").unwrap_or(wood))
}

/// Planks from one log, of the same wood.
/// Planks from a log (or stem). `None` for anything else, planks included, so a crafter never
/// tries to make planks out of planks.
pub fn planks(log: u16) -> Option<Recipe> {
    if !Material::Log.matches(log) {
        return None;
    }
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

/// What a tool's head is made of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Head {
    Wood,
    Stone,
    Iron,
}

/// A tool of kind `tool` (or of the kind an iron or stone material names), its head made of
/// planks, cobblestone or iron ingots.
pub fn tool(tool: Material, head: Head) -> Option<Recipe> {
    let (key, rows): (&str, &[&str]) = match tool.tool_kind()? {
        Material::Pickaxe => ("pickaxe", &["HHH", " S ", " S "]),
        Material::Axe => ("axe", &["HH", "HS", " S"]),
        Material::Hoe => ("hoe", &["HH", " S", " S"]),
        _ => ("shovel", &["H", "S", "S"]),
    };
    let (head_material, make) = match head {
        Head::Wood => (Material::Planks, "wooden"),
        Head::Stone => (Material::Cobblestone, "stone"),
        Head::Iron => (Material::IronIngot, "iron"),
    };
    Some(Recipe {
        grid: shape(rows, |c| {
            if c == 'S' {
                Ingredient::Any(Material::Stick)
            } else {
                Ingredient::Any(head_material)
            }
        }),
        result: id(&format!("{make}_{key}")),
        count: 1,
    })
}

/// How good a tool is: 0 wood or gold, 1 stone, 2 iron, 3 diamond, 4 netherite. Bots use and
/// keep the best they have.
pub fn tier(item: u16) -> u8 {
    let key = name(item);
    if key.starts_with("netherite_") {
        4
    } else if key.starts_with("diamond_") {
        3
    } else if key.starts_with("iron_") {
        2
    } else if key.starts_with("stone_") || key.starts_with("copper_") {
        // Copper tools mine what stone ones do.
        1
    } else {
        0
    }
}

/// Four torches from coal or charcoal (`fuel`) and a stick.
pub fn torch(fuel: u16) -> Recipe {
    Recipe {
        grid: vec![vec![Some(Ingredient::Item(fuel))], vec![Some(Ingredient::Any(Material::Stick))]],
        result: id("torch"),
        count: 4,
    }
}

/// A furnace: a ring of eight cobblestone.
pub fn furnace() -> Recipe {
    Recipe {
        grid: shape(&["CCC", "C C", "CCC"], |_| Ingredient::Any(Material::Cobblestone)),
        result: id("furnace"),
        count: 1,
    }
}

pub fn bucket() -> Recipe {
    Recipe {
        grid: shape(&["I I", " I "], |_| Ingredient::Any(Material::IronIngot)),
        result: id("bucket"),
        count: 1,
    }
}

/// Three iron doors from six ingots. No building asks for them yet.
pub fn iron_door() -> Recipe {
    Recipe {
        grid: shape(&["II", "II", "II"], |_| Ingredient::Any(Material::IronIngot)),
        result: id("iron_door"),
        count: 3,
    }
}

/// What goes into the furnace to make `output`, if the furnace makes it.
pub fn smelt_input(output: Material) -> Option<Material> {
    match output {
        Material::IronIngot => Some(Material::RawIron),
        Material::CopperIngot => Some(Material::RawCopper),
        Material::GoldIngot => Some(Material::RawGold),
        Material::Charcoal => Some(Material::Log),
        _ => None,
    }
}

/// What burns in the furnace, best first. Coal goes before wood, and planks before logs, since
/// a log burns no longer than one of the four planks it makes.
pub const FUELS: [Material; 4] = [Material::Coal, Material::Charcoal, Material::Planks, Material::Log];

/// How many ticks `item` burns in a furnace, from the server's own item data; 0 if it doesn't.
pub fn burn_ticks(item: u16) -> u16 {
    let Some(item) = Item::from_id(item) else {
        return 0;
    };
    ItemStack::new(1, item)
        .get_data_component::<CookingFuelImpl>()
        .map_or(0, |fuel| fuel.get_burn_ticks(false))
}

/// An item of a fuel material, to reckon how long it burns before there's one in hand.
pub fn fuel_example(fuel: Material) -> u16 {
    match fuel {
        Material::Coal => Item::COAL.id,
        Material::Charcoal => Item::CHARCOAL.id,
        Material::Planks => Item::OAK_PLANKS.id,
        _ => Item::OAK_LOG.id,
    }
}

/// Ticks the furnace takes over one item.
pub const SMELT_TICKS: u32 = 200;

/// How many of `fuel` it takes to smelt `items` items.
pub fn fuel_for(fuel: u16, items: u32) -> u32 {
    let burn = u32::from(burn_ticks(fuel));
    if burn == 0 {
        return 0;
    }
    (items * SMELT_TICKS).div_ceil(burn)
}

/// The ores a quarry turns up, by what they drop.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Ore {
    Coal,
    Iron,
    Copper,
    Gold,
    Redstone,
    Lapis,
    Diamond,
    Emerald,
}

impl Ore {
    /// The ore block `state` is, deepslate ones included.
    pub fn of(state: u16) -> Option<Self> {
        let block = BlockStateId::new_or_air(state).to_block();
        let key = block.name.strip_prefix("deepslate_").unwrap_or(block.name);
        Some(match key {
            "coal_ore" => Self::Coal,
            "iron_ore" => Self::Iron,
            "copper_ore" => Self::Copper,
            "gold_ore" => Self::Gold,
            "redstone_ore" => Self::Redstone,
            "lapis_ore" => Self::Lapis,
            "diamond_ore" => Self::Diamond,
            "emerald_ore" => Self::Emerald,
            _ => return None,
        })
    }

    /// What breaking it with the right pickaxe drops (Pumpkin's loot tables, without silk touch).
    pub fn drop(self) -> Material {
        match self {
            Self::Coal => Material::Coal,
            Self::Iron => Material::RawIron,
            Self::Copper => Material::RawCopper,
            Self::Gold => Material::RawGold,
            Self::Redstone => Material::Redstone,
            Self::Lapis => Material::Lapis,
            Self::Diamond => Material::Diamond,
            Self::Emerald => Material::Emerald,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Coal => "coal",
            Self::Iron => "iron",
            Self::Copper => "copper",
            Self::Gold => "gold",
            Self::Redstone => "redstone",
            Self::Lapis => "lapis",
            Self::Diamond => "diamond",
            Self::Emerald => "emerald",
        }
    }

    /// The pickaxe it takes to get the drop.
    pub fn pickaxe(self) -> Material {
        let block = match self {
            Self::Coal => &Block::COAL_ORE,
            Self::Iron => &Block::IRON_ORE,
            Self::Copper => &Block::COPPER_ORE,
            Self::Gold => &Block::GOLD_ORE,
            Self::Redstone => &Block::REDSTONE_ORE,
            Self::Lapis => &Block::LAPIS_ORE,
            Self::Diamond => &Block::DIAMOND_ORE,
            Self::Emerald => &Block::EMERALD_ORE,
        };
        pickaxe_for(block.default_state.id.as_u16()).unwrap_or(Material::Pickaxe)
    }
}

/// The least pickaxe that gets the drop from `state`, by the server's own tool rules: a
/// wooden one for stone and coal, stone for iron, copper and lapis, iron for gold, redstone and
/// diamonds. `None` if the block drops without a tool, or no pickaxe does it.
pub fn pickaxe_for(state: u16) -> Option<Material> {
    let block_state = BlockStateId::new_or_air(state).to_state();
    if !block_state.tool_required() {
        return None;
    }
    let block = BlockStateId::new_or_air(state).to_block();
    let gets = |item: &'static Item| ItemStack::new(1, item).is_correct_for_drops(block);
    [
        (&Item::WOODEN_PICKAXE, Material::Pickaxe),
        (&Item::STONE_PICKAXE, Material::StonePickaxe),
        (&Item::IRON_PICKAXE, Material::IronPickaxe),
    ]
    .into_iter()
    .find(|(item, _)| gets(item))
    .map(|(_, material)| material)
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
    fn fish_is_food() {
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
        let pickaxe = tool(Material::Pickaxe, Head::Stone).unwrap();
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

    #[test]
    fn new_recipes_match_vanilla() {
        let iron = tool(Material::IronPickaxe, Head::Iron).unwrap();
        assert_eq!(iron.result, Item::IRON_PICKAXE.id);
        assert_eq!(
            iron.ingredients(),
            vec![(Ingredient::Any(Material::IronIngot), 3), (Ingredient::Any(Material::Stick), 2)]
        );
        assert_eq!(tool(Material::IronHoe, Head::Iron).unwrap().result, Item::IRON_HOE.id);
        assert_eq!(tool(Material::Shovel, Head::Iron).unwrap().ingredients()[0], (Ingredient::Any(Material::IronIngot), 1));
        assert_eq!(tool(Material::Coal, Head::Wood), None);
        let torches = torch(Item::CHARCOAL.id);
        assert_eq!((torches.result, torches.count), (Item::TORCH.id, 4));
        assert!(torches.fits_inventory_grid());
        let furnace = furnace();
        assert_eq!(furnace.ingredients(), vec![(Ingredient::Any(Material::Cobblestone), 8)]);
        assert!(!furnace.fits_inventory_grid());
        assert_eq!(bucket().ingredients(), vec![(Ingredient::Any(Material::IronIngot), 3)]);
        assert_eq!((iron_door().result, iron_door().count), (Item::IRON_DOOR.id, 3));
    }

    #[test]
    fn better_tools_count_as_the_kind_and_rank_higher() {
        assert!(Material::Pickaxe.matches(Item::IRON_PICKAXE.id));
        assert!(Material::StonePickaxe.matches(Item::IRON_PICKAXE.id));
        assert!(!Material::StonePickaxe.matches(Item::WOODEN_PICKAXE.id));
        assert!(!Material::IronPickaxe.matches(Item::STONE_PICKAXE.id));
        assert!(Material::is_tool(Item::IRON_HOE.id));
        assert!(tier(Item::IRON_AXE.id) > tier(Item::STONE_AXE.id));
        assert_eq!(Material::StonePickaxe.tool_kind(), Some(Material::Pickaxe));
        assert_eq!(Material::Axe.iron(), Some(Material::IronAxe));
    }

    #[test]
    fn the_furnace_smelts_what_the_server_says() {
        use pumpkin_data::recipes::{CookingRecipeKind, get_cooking_recipe_with_ingredient};
        let smelts = |input: &'static Item| {
            get_cooking_recipe_with_ingredient(input, CookingRecipeKind::Smelting).map(|r| r.result.id)
        };
        assert_eq!(smelts(&Item::RAW_IRON), Some("minecraft:iron_ingot"));
        assert_eq!(smelts(&Item::RAW_COPPER), Some("minecraft:copper_ingot"));
        assert_eq!(smelts(&Item::OAK_LOG), Some("minecraft:charcoal"));
        assert_eq!(smelt_input(Material::IronIngot), Some(Material::RawIron));
        assert_eq!(smelt_input(Material::Charcoal), Some(Material::Log));
        // Coal burns eight items' worth, planks one and a half.
        assert_eq!(burn_ticks(Item::COAL.id), 1600);
        assert_eq!(burn_ticks(Item::OAK_PLANKS.id), 300);
        assert_eq!(burn_ticks(Item::COBBLESTONE.id), 0);
        assert_eq!(fuel_for(Item::COAL.id, 8), 1);
        assert_eq!(fuel_for(Item::OAK_PLANKS.id, 3), 2);
        assert!(FUELS.iter().all(|f| [Item::COAL.id, Item::CHARCOAL.id, Item::OAK_PLANKS.id, Item::OAK_LOG.id].iter().any(|&i| f.matches(i) && burn_ticks(i) > 0)));
    }

    #[test]
    fn ores_drop_what_they_should_with_the_right_pickaxe() {
        let state = |block: &Block| block.default_state.id.as_u16();
        assert_eq!(Ore::of(state(&Block::DEEPSLATE_IRON_ORE)), Some(Ore::Iron));
        assert_eq!(Ore::of(state(&Block::COAL_ORE)), Some(Ore::Coal));
        assert_eq!(Ore::of(state(&Block::STONE)), None);
        assert_eq!(Ore::Iron.drop(), Material::RawIron);
        // From the server's tool rules: iron needs stone, diamonds iron, coal and stone any.
        assert_eq!(Ore::Coal.pickaxe(), Material::Pickaxe);
        assert_eq!(Ore::Iron.pickaxe(), Material::StonePickaxe);
        assert_eq!(Ore::Copper.pickaxe(), Material::StonePickaxe);
        assert_eq!(Ore::Diamond.pickaxe(), Material::IronPickaxe);
        assert_eq!(pickaxe_for(state(&Block::STONE)), Some(Material::Pickaxe));
        assert_eq!(pickaxe_for(state(&Block::DIRT)), None);
    }
}
