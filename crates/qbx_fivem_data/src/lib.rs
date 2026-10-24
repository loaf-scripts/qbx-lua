use std::sync::OnceLock;

#[cfg(feature = "docs")]
mod references;
mod spread;

#[cfg(feature = "docs")]
pub use references::{
    control, controls, ped_config_flag, ped_config_flags, Control, PedConfigFlag, CONTROLS_SOURCE_URL,
    PED_CONFIG_FLAGS_SOURCE_URL,
};
pub use spread::{ArgKind, InvokeParam, Misplaced, ParamKind, Passed, Spread, WrapperParam};

static NATIVES: &str = include_str!("../data/natives.tsv");
#[cfg(feature = "docs")]
static NATIVE_DOCS: &str = include_str!("../data/natives_docs.tsv");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Client,
    Server,
    Shared,
}

impl Side {
    pub fn is_available_on(self, script_side: Side) -> bool {
        self == Side::Shared || script_side == Side::Shared || self == script_side
    }

    pub fn label(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Server => "server",
            Side::Shared => "shared",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Native {
    pub name: &'static str,
    pub side: Side,
    pub namespace: &'static str,
    pub hash: &'static str,
    returns: &'static str,
    params: &'static str,
    pub alias_of: Option<&'static str>,
    /// The hash, returned values and parameters of the server native of the same name, when they
    /// differ from those of the client one: `GetAllVehicles` returns a table on the server.
    server: Option<(&'static str, &'static str, &'static str)>,
    /// Whether it is read as `strict` reads it; see `strictly`.
    strict: bool,
}

impl Native {
    fn from_line(line: &'static str) -> Option<Self> {
        let mut cols = line.split('\t');
        let name = cols.next()?;
        let side = match cols.next()? {
            "c" => Side::Client,
            "s" => Side::Server,
            _ => Side::Shared,
        };
        let namespace = cols.next()?;
        let hash = cols.next()?;
        let returns = cols.next()?;
        let params = cols.next()?;
        let alias_of = cols.next().filter(|a| !a.is_empty());
        let server = match (cols.next(), cols.next(), cols.next()) {
            (Some(hash), Some(returns), Some(params)) => Some((hash, returns, params)),
            _ => None,
        };
        Some(Self { name, side, namespace, hash, returns, params, alias_of, server, strict: false })
    }

    /// The native as `strict` reads it, when `strict` holds: every parameter is required but the
    /// pointer that the wrapper takes as an initial value, as the native data declares no other
    /// optional, and a call has to pass the `false` of a boolean that it may otherwise leave out.
    pub fn strictly(self, strict: bool) -> Self {
        Self { strict, ..self }
    }

    /// The native that code on `side` calls: on the server, the server native of the same name
    /// when its signature differs from the client one.
    pub fn on(self, side: Option<Side>) -> Self {
        match (side, self.server) {
            (Some(Side::Server), Some((hash, returns, params))) => {
                Self { side: Side::Server, namespace: "CFX", hash, returns, params, server: None, ..self }
            }
            _ => self,
        }
    }

    /// The types of the values it returns: its result, then the values of the pointers it fills. A
    /// `table` has the LuaCATS type of `RETURN_TYPES` where that table gives one.
    pub fn returns(&self) -> impl Iterator<Item = &'static str> {
        let native = self.name;
        self.returns.split(',').filter(|r| !r.is_empty() && *r != "void").map(move |ty| match ty {
            "table" => RETURN_TYPES.iter().find(|(owner, _)| *owner == native).map_or(ty, |(_, ty)| ty),
            _ => ty,
        })
    }

    /// `(name, type, optional)` triples of the parameters that the Lua wrapper takes. A call may
    /// leave out an optional parameter, which the native then reads as 0 or false: the pointer that
    /// the wrapper takes as an initial value, and, unless the native is read `strictly`, the
    /// trailing booleans after the first parameter. A function parameter has the LuaCATS type of
    /// `CALLBACK_TYPES` where that table gives one.
    pub fn params(&self) -> impl Iterator<Item = (&'static str, &'static str, bool)> {
        let params = self.wrapper_params().filter(|param| param.kind != ParamKind::Filled);
        params.map(|param| (param.name, param.ty, param.optional))
    }

    /// The parameters of the native in the order it declares them, as its Lua wrapper passes them
    /// on, with the pointers the wrapper fills itself. The table writes the pointer that the
    /// wrapper takes `&name`, and one it fills `*name`.
    pub fn wrapper_params(&self) -> impl Iterator<Item = WrapperParam> {
        let (native, strict) = (self.name, self.strict);
        let declared = self.params.split(',').filter(|p| !p.starts_with('+'));
        declared.filter_map(|p| p.split_once(':')).map(move |(name, ty)| {
            let (name, filled) = name.strip_prefix('*').map_or((name, false), |name| (name, true));
            let (name, taken) = name.strip_prefix('&').map_or((name, false), |name| (name, true));
            let (name, optional) = name.strip_suffix('?').map_or((name, false), |name| (name, true));
            let optional = optional && (taken || !strict);
            let callback = CALLBACK_TYPES.iter().find(|(owner, param, _)| *owner == native && *param == name);
            let ty = callback.map_or(ty, |(_, _, ty)| ty);
            let kind = match ty {
                _ if filled => ParamKind::Filled,
                _ if taken => ParamKind::Pointer,
                "Hash" => ParamKind::Hash,
                "string" => ParamKind::String,
                "table" => ParamKind::Object,
                ty if ty == "function" || ty.starts_with("fun(") => ParamKind::Function,
                _ => ParamKind::Value,
            };
            WrapperParam { name, ty, optional, kind }
        })
    }

    /// The parameters that `Citizen.InvokeNative` passes to the native, each argument as it is
    /// given: those of its Lua wrapper, with the pointers the wrapper fills, and then those that
    /// only the game native takes. A call has to give each pointer a `Citizen.PointerValue*`
    /// marker, and may leave out what the wrapper may leave out, as FiveM fills the arguments a
    /// call leaves out with 0, and each parameter that only the game takes.
    pub fn invoke_params(&self) -> impl Iterator<Item = InvokeParam> {
        let declared = self.wrapper_params().map(|param| InvokeParam {
            name: param.name,
            ty: param.ty,
            optional: param.optional && !matches!(param.kind, ParamKind::Filled | ParamKind::Pointer),
            kind: param.kind,
            extra: false,
        });
        let extras = self.params.split(',').filter_map(|p| p.strip_prefix('+')?.split_once(':'));
        declared.chain(extras.map(|(name, ty)| {
            let (name, pointer) = name.strip_prefix('*').map_or((name, false), |name| (name, true));
            let kind = match ty {
                _ if pointer => ParamKind::Filled,
                "Hash" => ParamKind::Hash,
                "string" => ParamKind::String,
                _ => ParamKind::Value,
            };
            InvokeParam { name, ty, optional: true, kind, extra: true }
        }))
    }

    /// The parameters that only the game native takes, after those FiveM declares, which its Lua
    /// wrapper does not pass, as the `p1` of `SetVehicleOnGroundProperly`. NativeDB lists them.
    pub fn extra_params(&self) -> impl Iterator<Item = InvokeParam> {
        self.invoke_params().filter(|param| param.extra)
    }

    /// Whether the first of `returns` is the result of the native, rather than the value of a
    /// pointer it fills: the table writes `void` ahead of the pointers of a native without one.
    pub fn returns_result(&self) -> bool {
        !self.returns.is_empty() && !self.returns.starts_with("void")
    }

    pub fn signature(&self) -> String {
        self.signature_returning(&self.returns().collect::<Vec<_>>())
    }

    /// `signature`, with `returns` written for the types of the values it returns.
    pub fn signature_returning(&self, returns: &[&str]) -> String {
        let params: Vec<String> =
            self.params().map(|(n, t, optional)| format!("{n}{}: {t}", if optional { "?" } else { "" })).collect();
        let mut out = format!("function {}({})", self.name, params.join(", "));
        if !returns.is_empty() {
            out.push_str(": ");
            out.push_str(&returns.join(", "));
        }
        out
    }
}

/// The LuaCATS types of the function parameters of natives, which the native data only calls
/// `function`, as their documentation describes the functions: `(native, parameter, type)`. The
/// classes they name are declared in the stubs. `RegisterRawNuiCallback` is left out, as nothing
/// documents what its callback receives.
pub static CALLBACK_TYPES: &[(&str, &str, &str)] = &[
    ("RegisterCommand", "handler", "fun(source: integer, args: string[], rawCommand: string)"),
    (
        "AddStateBagChangeHandler",
        "handler",
        "fun(bagName: string, key: string, value: any, reserved: number, replicated: boolean)",
    ),
    ("AddConvarChangeListener", "handler", "fun(conVarName: string, reserved: any)"),
    ("RegisterConsoleListener", "listener", "fun(channel: string, message: string)"),
    ("SetHttpHandler", "handler", "fun(request: HttpHandlerRequest, response: HttpHandlerResponse)"),
    ("RegisterNuiCallback", "callback", "fun(data: unknown, cb: fun(response: any))"),
    ("RegisterRawKeymap", "onKeyDown", "fun()|nil"),
    ("RegisterRawKeymap", "onKeyUp", "fun()|nil"),
    ("ScanResourceRoot", "callback", "fun(results: table)"),
    ("RegisterResourceBuildTaskFactory", "factoryFn", "fun(): ResourceBuildTask"),
    ("RegisterArchetypes", "factory", "fun(): table[]"),
];

/// The LuaCATS types of the tables that natives return, which the native data only calls `table`:
/// `(native, type)`. Each is what the native serializes in the source of the runtime: a list of
/// handles, hashes or names, of `[a, b]` pairs, or of command objects. `GetStateBagValue` gives the
/// stored value itself, which may be of any type.
pub static RETURN_TYPES: &[(&str, &str)] = &[
    ("DoorSystemGetActive", "[Hash, Object][]"),
    ("GetActivePlayers", "Player[]"),
    ("GetAllObjects", "Object[]"),
    ("GetAllPeds", "Ped[]"),
    ("GetAllRopes", "integer[]"),
    ("GetAllTrackJunctions", "integer[]"),
    ("GetAllVehicleModels", "string[]"),
    ("GetAllVehicles", "Vehicle[]"),
    ("GetClosestTrackNodes", "[integer, integer][]"),
    ("GetEntitiesInRadius", "Entity[]"),
    ("GetGamePool", "Entity[]"),
    ("GetPedDecorations", "[Hash, Hash][]"),
    ("GetRegisteredCommands", "{ name: string, resource: string, arity: integer }[]"),
    ("GetResourceCommands", "{ name: string, resource: string, arity: integer }[]"),
    ("GetStateBagKeys", "string[]"),
    ("GetStateBagValue", "any"),
];

struct LineTable {
    text: &'static str,
    starts: Vec<u32>,
}

impl LineTable {
    fn new(text: &'static str) -> Self {
        let mut starts = vec![0u32];
        starts.extend(text.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i as u32 + 1));
        if starts.last().is_some_and(|&s| s as usize >= text.len()) {
            starts.pop();
        }
        Self { text, starts }
    }

    fn line(&self, index: usize) -> &'static str {
        let start = self.starts[index] as usize;
        let end = self.starts.get(index + 1).map_or(self.text.len(), |&e| e as usize);
        self.text[start..end].trim_end_matches(['\n', '\r'])
    }

    fn key(line: &str) -> &str {
        line.split('\t').next().unwrap_or(line)
    }

    fn find(&self, key: &str) -> Option<&'static str> {
        let (mut lo, mut hi) = (0usize, self.starts.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let line = self.line(mid);
            match Self::key(line).cmp(key) {
                std::cmp::Ordering::Equal => return Some(line),
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }
}

fn native_table() -> &'static LineTable {
    static TABLE: OnceLock<LineTable> = OnceLock::new();
    TABLE.get_or_init(|| LineTable::new(NATIVES))
}

pub fn native(name: &str) -> Option<Native> {
    native_table().find(name).and_then(Native::from_line)
}

/// The native that `Citizen.InvokeNative` calls for `hash`: on the server, the server native of a
/// name whose client native has another signature, when `hash` is its own.
pub fn native_by_hash(hash: u64) -> Option<Native> {
    static HASHES: OnceLock<std::collections::HashMap<u64, (usize, bool)>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let table = native_table();
        let parse = |hash: &str| u64::from_str_radix(hash.strip_prefix("0x")?, 16).ok();
        let mut hashes = std::collections::HashMap::new();
        for index in 0..table.starts.len() {
            let Some(native) = Native::from_line(table.line(index)) else { continue };
            // An alias shares the hash of the native it names.
            if let Some(hash) = parse(native.hash).filter(|_| native.alias_of.is_none()) {
                hashes.insert(hash, (index, false));
            }
            if let Some(hash) = native.server.and_then(|(hash, ..)| parse(hash)) {
                hashes.insert(hash, (index, true));
            }
        }
        hashes
    });
    let &(index, server) = hashes.get(&hash)?;
    let native = Native::from_line(native_table().line(index))?;
    Some(if server { native.on(Some(Side::Server)) } else { native })
}

pub fn natives() -> impl Iterator<Item = Native> {
    let table = native_table();
    (0..table.starts.len()).filter_map(|i| Native::from_line(table.line(i)))
}

pub fn native_count() -> usize {
    native_table().starts.len()
}

/// Every native is also callable through its hash as `N_0x...`, whether or not it is documented.
pub fn is_hash_native_name(name: &str) -> bool {
    name.strip_prefix("N_0x").is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(feature = "docs")]
pub fn native_docs(name: &str) -> Option<String> {
    static TABLE: OnceLock<LineTable> = OnceLock::new();
    let table = TABLE.get_or_init(|| LineTable::new(NATIVE_DOCS));
    let target = native(name).and_then(|n| n.alias_of).unwrap_or(name);
    let line = table.find(target)?;
    let (_, escaped) = line.split_once('\t')?;
    let mut out = String::with_capacity(escaped.len());
    let mut chars = escaped.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    Some(out)
}

pub struct Stub {
    pub name: &'static str,
    pub side: Side,
    /// Whether it declares Lua standard libraries rather than CfxLua additions.
    pub library: bool,
    pub source: &'static str,
}

const fn stub(name: &'static str, side: Side, library: bool, source: &'static str) -> Stub {
    Stub { name, side, library, source }
}

/// The runtime definitions. FiveM only opens the `io` and `os` libraries on the server
/// (`IS_FXSERVER` in citizen-scripting-lua's `LuaScriptRuntime.cpp`), so `lua54_server.lua` holds
/// them; stubs extending a table come after the one declaring it.
pub static STUBS: &[Stub] = &[
    stub("lua54.lua", Side::Shared, true, include_str!("../stubs/lua54.lua")),
    stub("lua54_server.lua", Side::Server, true, include_str!("../stubs/lua54_server.lua")),
    stub("cfx.lua", Side::Shared, false, include_str!("../stubs/cfx.lua")),
    stub("glm.lua", Side::Shared, false, include_str!("../stubs/glm.lua")),
    stub("cfx_client.lua", Side::Client, false, include_str!("../stubs/cfx_client.lua")),
    stub("cfx_server.lua", Side::Server, false, include_str!("../stubs/cfx_server.lua")),
    stub("cfx_events.lua", Side::Shared, false, EVENTS_STUB),
];

static EVENTS_STUB: &str = include_str!("../stubs/cfx_events.lua");

/// An event that FiveM itself triggers, such as `onResourceStop` or `playerDropped`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinEvent {
    pub name: &'static str,
    /// The only side that triggers it, or `Shared` when both do.
    pub side: Side,
}

/// The events that FiveM itself triggers, as the `---@field` lines of the `CfxEvents` class in
/// `cfx_events.lua` declare them: a `(client)` or `(server)` before the name scopes one to that side.
pub fn builtin_events() -> &'static [BuiltinEvent] {
    static EVENTS: OnceLock<Vec<BuiltinEvent>> = OnceLock::new();
    EVENTS.get_or_init(|| {
        let class = EVENTS_STUB.lines().skip_while(|line| *line != "---@class CfxEvents").skip(1);
        class
            .map_while(|line| line.strip_prefix("---@field "))
            .filter_map(|field| {
                let (side, field) = match field.split_once(") ") {
                    Some(("(client", rest)) => (Side::Client, rest),
                    Some(("(server", rest)) => (Side::Server, rest),
                    _ => (Side::Shared, field),
                };
                Some(BuiltinEvent { name: field.split(' ').next()?, side })
            })
            .collect()
    })
}

/// The event `name` when FiveM itself triggers it.
pub fn builtin_event(name: &str) -> Option<BuiltinEvent> {
    builtin_events().iter().find(|event| event.name == name).copied()
}

pub struct KnownImport {
    pub path: &'static str,
    pub globals: &'static [&'static str],
    /// The imports the file runs itself, as `@ox_core/lib/init.lua` runs `@ox_lib/init.lua` when
    /// `lib` is not defined yet, so loading it loads them too.
    pub loads: &'static [&'static str],
}

/// Globals provided by commonly imported `@resource/file.lua` scripts, used when the
/// providing resource is not part of the linted tree (the usual case in single-repo CI).
pub static KNOWN_IMPORTS: &[KnownImport] = &[
    KnownImport {
        path: "@ox_lib/init.lua",
        globals: &["lib", "cache", "locale", "require", "SetInterval", "ClearInterval"],
        loads: &[],
    },
    KnownImport { path: "@oxmysql/lib/MySQL.lua", globals: &["MySQL"], loads: &[] },
    KnownImport { path: "@qbx_core/modules/lib.lua", globals: &["qbx"], loads: &[] },
    KnownImport { path: "@qbx_core/modules/playerdata.lua", globals: &["QBX"], loads: &[] },
    KnownImport { path: "@qbx_core/shared/locale.lua", globals: &["Lang", "Locale"], loads: &[] },
    KnownImport { path: "@qb-core/shared/locale.lua", globals: &["Lang", "Locale"], loads: &[] },
    KnownImport { path: "@es_extended/imports.lua", globals: &["ESX"], loads: &[] },
    KnownImport {
        path: "@es_extended/locale.lua",
        globals: &["Locales", "Translate", "TranslateCap", "_U", "_"],
        loads: &[],
    },
    KnownImport { path: "@ox_core/lib/init.lua", globals: &["Ox"], loads: &["@ox_lib/init.lua"] },
    KnownImport { path: "@ox_core/imports/client.lua", globals: &["Ox", "player", "NetEventHandler"], loads: &[] },
    KnownImport { path: "@ox_core/imports/server.lua", globals: &["Ox"], loads: &[] },
    KnownImport { path: "@PolyZone/client.lua", globals: &["PolyZone"], loads: &[] },
    KnownImport { path: "@PolyZone/BoxZone.lua", globals: &["BoxZone"], loads: &[] },
    KnownImport { path: "@PolyZone/CircleZone.lua", globals: &["CircleZone"], loads: &[] },
    KnownImport { path: "@PolyZone/ComboZone.lua", globals: &["ComboZone"], loads: &[] },
    KnownImport { path: "@PolyZone/EntityZone.lua", globals: &["EntityZone"], loads: &[] },
    KnownImport { path: "@menuv/menuv.lua", globals: &["MenuV"], loads: &[] },
    KnownImport { path: "@mysql-async/lib/MySQL.lua", globals: &["MySQL"], loads: &[] },
    KnownImport { path: "@async/async.lua", globals: &["Async"], loads: &[] },
];

pub fn known_import(path: &str) -> Option<&'static KnownImport> {
    KNOWN_IMPORTS.iter().find(|import| import.path.eq_ignore_ascii_case(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_natives() {
        let native = native("GetEntityCoords").unwrap();
        assert_eq!(native.returns().collect::<Vec<_>>(), ["vector3"]);
        assert_eq!(native.params().next(), Some(("entity", "Entity", false)));
        assert_eq!(super::native("GetPlayerIdentifier").unwrap().side, Side::Server);
        assert!(super::native("NotARealNative").is_none());
        assert!(native_count() > 6000);
    }

    #[test]
    fn server_natives_keep_their_own_signature() {
        let vehicles = native("GetAllVehicles").unwrap();
        assert_eq!(vehicles.on(Some(Side::Client)).returns().collect::<Vec<_>>(), ["integer", "integer"]);
        assert_eq!(vehicles.on(None).returns().collect::<Vec<_>>(), ["integer", "integer"]);
        let server = vehicles.on(Some(Side::Server));
        assert_eq!(server.returns().collect::<Vec<_>>(), ["Vehicle[]"]);
        assert_eq!((server.side, server.namespace, server.hash), (Side::Server, "CFX", "0x332169F5"));
        let weapon = native("GetCurrentPedWeapon").unwrap().on(Some(Side::Server));
        assert_eq!(weapon.signature(), "function GetCurrentPedWeapon(ped: Ped): Hash");
        // A native without a server signature of its own is the same everywhere.
        let health = native("GetEntityHealth").unwrap();
        assert_eq!(health.on(Some(Side::Server)).hash, health.hash);
    }

    #[test]
    fn pointers_follow_the_lua_wrappers() {
        let shape = |name: &str| {
            let native = native(name).unwrap();
            (native.params().collect::<Vec<_>>(), native.returns().collect::<Vec<_>>())
        };
        // Two pointers: both are returned, neither is an argument.
        assert_eq!(shape("GetGroupSize"), (vec![("groupID", "integer", false)], vec!["integer", "integer"]));
        // The one pointer, last: an optional initial value, and returned.
        assert_eq!(
            shape("GetEntityPlayerIsFreeAimingAt"),
            (vec![("player", "Player", false), ("entity", "Entity", true)], vec!["boolean", "Entity"])
        );
        // A native that releases the handle it is given needs one.
        assert_eq!(shape("DeleteEntity"), (vec![("entity", "Entity", false)], vec!["Entity"]));
        let server = native("DeleteEntity").unwrap().on(Some(Side::Server));
        assert_eq!(server.returns().count(), 0, "the server native takes the handle itself");
        // The wrapper reads an Any* as an integer, and passes none it does not take.
        assert_eq!(shape("DataarrayGetInt"), (vec![("arrayIndex", "integer", false)], vec!["integer", "integer"]));
        assert_eq!(
            native("GetEntityPlayerIsFreeAimingAt").unwrap().signature(),
            "function GetEntityPlayerIsFreeAimingAt(player: Player, entity?: Entity): boolean, Entity"
        );
        // The values of the pointers are told from a result.
        assert!(native("GetEntityPlayerIsFreeAimingAt").unwrap().returns_result());
        assert!(!native("GetGroupSize").unwrap().returns_result());
        assert!(!native("DeleteEntity").unwrap().returns_result());
        assert_eq!(
            native("GetEntityPlayerIsFreeAimingAt").unwrap().signature_returning(&["1|false", "Entity"]),
            "function GetEntityPlayerIsFreeAimingAt(player: Player, entity?: Entity): 1|false, Entity"
        );
    }

    #[test]
    fn invoke_native_passes_the_parameters_the_game_takes() {
        let params = |native: Native| {
            native.invoke_params().map(|p| (p.name, p.ty, p.optional, p.is_pointer(), p.extra)).collect::<Vec<_>>()
        };
        // NativeDB knows a parameter that FiveM does not declare, which the Lua wrapper does not pass.
        let ground = native("SetVehicleOnGroundProperly").unwrap();
        assert_eq!(params(ground), [("vehicle", "Vehicle", false, false, false), ("p1", "number", true, false, true)]);
        assert_eq!(ground.signature(), "function SetVehicleOnGroundProperly(vehicle: Vehicle): boolean");
        assert_eq!(ground.extra_params().map(|p| p.name).collect::<Vec<_>>(), ["p1"]);
        // Pointers take a marker, so a call leaves none out, but it may leave out trailing booleans.
        let aiming = native("GetEntityPlayerIsFreeAimingAt").unwrap();
        assert_eq!(
            params(aiming),
            [("player", "Player", false, false, false), ("entity", "Entity", false, true, false)]
        );
        let size = native("GetGroupSize").unwrap();
        assert_eq!(params(size)[1], ("unknown", "integer", false, true, false));
        let coords = native("GetEntityCoords").unwrap();
        assert_eq!(params(coords)[1], ("alive", "boolean", true, false, false));
        assert!(!params(coords.strictly(true))[1].2);
        // A native is found by the hash that `Citizen.InvokeNative` takes, and the server native of a
        // name by its own.
        assert_eq!(native_by_hash(0x49733E92263139D1).map(|n| n.name), Some("SetVehicleOnGroundProperly"));
        let server = native_by_hash(0x332169F5).unwrap();
        assert_eq!((server.name, server.side), ("GetAllVehicles", Side::Server));
        assert!(native_by_hash(0x1234).is_none());
    }

    #[test]
    fn calls_may_leave_out_trailing_parameters_that_mean_0_or_false() {
        let optional = |name: &str, side| {
            let native = native(name).unwrap().on(side);
            native.params().map(|(name, _, optional)| (name, optional)).collect::<Vec<_>>()
        };
        assert_eq!(optional("GetEntityCoords", None), [("entity", false), ("alive", true)]);
        assert_eq!(optional("GetEntityCoords", Some(Side::Server)), [("entity", false)]);
        assert_eq!(
            native("GetEntityCoords").unwrap().signature(),
            "function GetEntityCoords(entity: Entity, alive?: boolean): vector3"
        );
        let coords = optional("SetEntityCoords", None);
        assert_eq!(coords.iter().filter(|(_, optional)| *optional).count(), 4, "{coords:?}");
        assert_eq!(optional("SetNuiFocus", None), [("hasFocus", false), ("hasCursor", true)]);
        // The first parameter, and those before one that is no boolean, are needed.
        assert_eq!(optional("SetNuiFocusKeepInput", None), [("keepInput", false)]);
        assert_eq!(optional("GetEntityRotation", None), [("entity", false), ("rotationOrder", false)]);
        assert_eq!(optional("GetResourceMetadata", None).last(), Some(&("index", false)));

        // Read strictly, only the pointer that the wrapper takes stays optional.
        let strictly = |name: &str| {
            let native = native(name).unwrap().strictly(true);
            native.params().map(|(name, _, optional)| (name, optional)).collect::<Vec<_>>()
        };
        assert_eq!(strictly("GetEntityCoords"), [("entity", false), ("alive", false)]);
        assert_eq!(strictly("GetEntityPlayerIsFreeAimingAt"), [("player", false), ("entity", true)]);
        let coords = native("GetEntityCoords").unwrap().strictly(true);
        assert_eq!(coords.signature(), "function GetEntityCoords(entity: Entity, alive: boolean): vector3");
        assert_eq!(coords.on(Some(Side::Client)).params().nth(1), Some(("alive", "boolean", false)));
    }

    #[test]
    fn callback_types_name_function_parameters() {
        for (name, param, ty) in CALLBACK_TYPES {
            let native = native(name).unwrap_or_else(|| panic!("{name} is no native"));
            let declared = native.params.split(',').filter_map(|p| p.split_once(':')).find(|(n, _)| n == param);
            assert_eq!(declared.map(|(_, ty)| ty), Some("function"), "{name}({param})");
            assert!(native.params().any(|(n, t, _)| n == *param && t == *ty));
        }
    }

    #[test]
    fn return_types_name_tables_that_natives_return() {
        for (name, ty) in RETURN_TYPES {
            let native = native(name).unwrap_or_else(|| panic!("{name} is no native"));
            let returns = native.server.map_or(native.returns, |(_, server, _)| server);
            assert!(
                native.returns.split(',').chain(returns.split(',')).any(|r| r == "table"),
                "{name} returns no table"
            );
            let side = native.server.map(|_| Side::Server);
            assert!(native.on(side).returns().any(|r| r == *ty), "{name}");
        }
    }

    #[test]
    fn natives_are_sorted_for_binary_search() {
        let names: Vec<&str> = natives().map(|n| n.name).collect();
        assert!(names.windows(2).all(|w| w[0] < w[1]));
        assert!(names.iter().all(|n| native(n).is_some()));
    }

    #[test]
    fn hash_names() {
        assert!(is_hash_native_name("N_0xabcdef12"));
        assert!(!is_hash_native_name("N_0x"));
        assert!(!is_hash_native_name("Foo"));
    }

    #[test]
    fn builtin_events_keep_their_side() {
        let side = |name| builtin_event(name).map(|event| event.side);
        assert_eq!(side("onResourceStop"), Some(Side::Shared));
        assert_eq!(side("onClientResourceStart"), Some(Side::Client));
        assert_eq!(side("playerDropped"), Some(Side::Server));
        assert_eq!(side("rconCommand"), Some(Side::Server));
        for name in ["explosionEvent", "fireEvent", "serverEntityCreated", "onPedDeath", "stopNetworkSyncedSceneEvent"]
        {
            assert_eq!(side(name), Some(Side::Server), "{name}");
        }
        assert_eq!(side("onPlayerDropped"), Some(Side::Client));
        assert_eq!(side("CEventGunShot"), Some(Side::Client));
        assert_eq!(side("setModel"), None, "the fields of other classes are no events");
        assert_eq!(builtin_events().len(), 189);
    }

    #[cfg(feature = "docs")]
    #[test]
    fn docs_are_unescaped() {
        let docs = native_docs("GetEntityCoords").unwrap();
        assert!(docs.contains("coordinates"));
        assert!(docs.contains('\n'));
    }
}
