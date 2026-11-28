use anyhow::{Result, bail};
use clap::ValueEnum;
use heck::*;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::hash::{Hash, Hasher};
use std::mem;
use wit_bindgen_core::abi::{self, AbiVariant, Bindgen, Bitcast, Instruction, LiftLower, WasmType};
use wit_bindgen_core::{
    Direction, Files, InterfaceGenerator as _, Ns, Source, WorldGenerator, dealias, uwrite,
    uwriteln, wit_parser::*,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum OutsideKind {
    Imported,
    Exported,
    Both,
}

impl OutsideKind {
    fn also_import(&self) -> OutsideKind {
        match self {
            OutsideKind::Imported => OutsideKind::Imported,
            OutsideKind::Exported => OutsideKind::Both,
            OutsideKind::Both => OutsideKind::Both,
        }
    }
    fn also_export(&self) -> OutsideKind {
        match self {
            OutsideKind::Imported => OutsideKind::Both,
            OutsideKind::Exported => OutsideKind::Exported,
            OutsideKind::Both => OutsideKind::Both,
        }
    }

    fn is_imported(&self) -> bool {
        match self {
            OutsideKind::Exported => false,
            _ => true,
        }
    }

    fn is_exported(&self) -> bool {
        match self {
            OutsideKind::Imported => false,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
struct InterfaceNameInfo {
    /// fully qualified wit interface name, i.e. with package and version
    fq_wit_name: String,
    kotlin_name: String,
}

// NOTE: The following complicated machinery is to deal with the problem that interface references
//       are messy. The idea is that any interface reference *could be* an anonymous reference
//       (referenced by a name, not an id). So `ReferencedMaybeAnonymousInterface` is the more
//       general case, while `ReferencedNonAnonymousInterface` is the stricter case where we know
//       for sure that it's not anonymous (i.e. it has an id).

#[derive(Debug, Clone)]
struct ReferencedInterface<IdType> {
    id: IdType,
    name_info: InterfaceNameInfo,
}

type ReferencedNonAnonymousInterface = ReferencedInterface<InterfaceId>;
/// Can also be generating root (aka world-level, aka in-place) functions, these don't have an interface id
type ReferencedMaybeAnonymousInterface = ReferencedInterface<Option<InterfaceId>>;

impl Hash for ReferencedMaybeAnonymousInterface {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if let Some(id) = &self.id {
            id.hash(state);
        } else {
            self.name_info.hash(state);
        }
    }
}

impl PartialEq<Self> for ReferencedMaybeAnonymousInterface {
    fn eq(&self, other: &Self) -> bool {
        if let (Some(id), Some(id_other)) = (&self.id, &other.id) {
            id == id_other
        } else {
            self.name_info == other.name_info
        }
    }
}

impl Hash for ReferencedNonAnonymousInterface {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl PartialEq<Self> for ReferencedNonAnonymousInterface {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl ReferencedNonAnonymousInterface {
    fn create_unified_referenced_interface_name(
        resolve: &Resolve,
        world_key: &WorldKey,
        id: InterfaceId,
    ) -> Self {
        let kotlin_name = kotlin_interface_name_from_world_key(resolve, &world_key);
        let fq_wit_name = resolve.name_world_key(&world_key);
        let id = unify_interface_id_by_package(resolve, id);
        ReferencedInterface {
            name_info: InterfaceNameInfo {
                kotlin_name,
                fq_wit_name,
            },
            id,
        }
    }
}

impl Eq for ReferencedNonAnonymousInterface {}
impl Eq for ReferencedMaybeAnonymousInterface {}

impl From<ReferencedNonAnonymousInterface> for ReferencedMaybeAnonymousInterface {
    fn from(non_anon: ReferencedNonAnonymousInterface) -> Self {
        ReferencedInterface {
            id: Some(non_anon.id),
            name_info: non_anon.name_info,
        }
    }
}

impl From<InterfaceNameInfo> for ReferencedMaybeAnonymousInterface {
    fn from(name_info: InterfaceNameInfo) -> Self {
        ReferencedMaybeAnonymousInterface {
            id: None,
            name_info,
        }
    }
}

#[derive(Default)]
struct GenerationPlan {
    interfaces: IndexMap<ReferencedNonAnonymousInterface, OutsideKind>,
    // the same in-place function cannot be declared imported and exported at the same time, so just tracking them without being able to retrieve them easily is enough
    in_place_funcs: Vec<(String, Function, OutsideKind)>,
}

#[derive(Default)]
struct Kotlin {
    src: Source,
    private_src: Source,
    export_stubs_src: Source,
    opts: Opts,
    names: Ns,
    world: String,
    sizes: SizeAlign,

    generation_plan: GenerationPlan,

    // this is only an option to auto-derive default, in reality it will always be filled
    world_id: Option<WorldId>,
    tuple_counts: HashSet<usize>,
    interface_kotlin_names: HashMap<InterfaceId, String>,
    exported_resources: HashSet<TypeId>,
}

#[derive(Default)]
pub struct ResourceInfo {
    pub direction: Direction,
}

#[derive(clap::ValueEnum, Debug, Clone)]
pub enum KotlinVisibility {
    Public,
    Internal,
    Protected,
    Private,
}

#[derive(clap::ValueEnum, Debug, Clone, PartialEq)]
pub enum CabiReallocFreeingStrategy {
    /// Always free all cabi_realloc memory whenever possible. This is the legacy style of
    /// bindings-generation, which is incompatible with the WASI preview 1 adapter (see https://youtrack.jetbrains.com/issue/KT-86415).
    FreeAll,
    /// Default: Only free cabi_realloc memory as allocated by the canonical ABI, instead of freeing
    /// everything periodically. This is not supported by older Kotlin compiler versions (only
    /// versions that https://youtrack.jetbrains.com/issue/KT-88998 lists as "Available in").
    FreeIndividually,
}

impl Default for CabiReallocFreeingStrategy {
    fn default() -> Self {
        CabiReallocFreeingStrategy::FreeIndividually
    }
}

#[derive(Default, Debug, Clone)]
#[cfg_attr(feature = "clap", derive(clap::Args))]
pub struct Opts {
    /// Generate stubs export implementation
    #[cfg_attr(feature = "clap", arg(long))]
    pub generate_stubs: bool,

    // TODO think about exact default
    /// Which kotlin `package` declarations to generate at the start of files
    #[cfg_attr(feature = "clap", arg(long, default_value = "bindings"))]
    pub kotlin_package_name: String,

    // TODO make mandatory, or otherwise improve discoverability of this
    /// Which kotlin packages to import at the start of files.
    /// Comma-separated list of package names
    #[cfg_attr(feature = "clap", arg(long, value_delimiter = ','))]
    pub kotlin_imports: Option<Vec<String>>,

    /// Which visibility modifier should be prepended to the Kotlin declarations generated for the corresponding WIT declarations.
    ///
    /// NOTE that this will also influence:
    /// - the visibility of the generated export stubs, in order for those to still compile,
    ///   if they were still all public by default, they could expose e.g. internal visibility types
    /// - the visibility of other helper declarations that wit-bindgen generates to support the generated Kotlin code.
    #[cfg_attr(feature = "clap", arg(long, verbatim_doc_comment))]
    pub declaration_visibility: Option<KotlinVisibility>,

    /// Generate cabi_realloc as a @WasmExport'ed function in ComponentSupport.kt
    #[cfg_attr(feature = "clap", arg(long, default_value = "false", action = clap::ArgAction::Set))]
    pub generate_cabi_realloc_export: bool,

    #[cfg_attr(feature = "clap", arg(long, default_value = "free-individually"))]
    pub cabi_realloc_freeing_strategy: CabiReallocFreeingStrategy,
}

impl Opts {
    pub const SUPPORT_KT_SUBPACKAGE: &str = "runtime";

    pub fn support_package_fqn(&self, unqualified_name: &str) -> String {
        format!(
            "{}.{}.{}",
            self.kotlin_package_name,
            Opts::SUPPORT_KT_SUBPACKAGE,
            unqualified_name
        )
    }

    pub fn build(&self) -> Box<dyn WorldGenerator> {
        let mut r = Kotlin::default();
        r.opts = self.clone();
        Box::new(r)
    }

    pub fn maybe_push_declaration_visibility_str(&self, src: &mut String) {
        if let Some(visibility) = &self.declaration_visibility {
            // use the underlying mut string, because there are no newlines/indentation here, so we are guaranteed to not accidentally reindent by using src directly
            src.push_str(visibility.to_possible_value().unwrap().get_name());
            src.push_str(" ");
        }
    }
    pub fn maybe_push_declaration_visibility_src(&self, src: &mut Source) {
        self.maybe_push_declaration_visibility_str(src.as_mut_string());
    }
}

impl WorldGenerator for Kotlin {
    fn preprocess(&mut self, resolve: &Resolve, world: WorldId) -> Result<()> {
        let name = &resolve.worlds[world].name;
        self.world = name.to_string();
        self.sizes.fill(resolve)?;
        self.world_id = Some(world);
        Ok(())
    }

    fn import_interface(
        &mut self,
        resolve: &Resolve,
        name: &WorldKey,
        id: InterfaceId,
        _files: &mut Files,
    ) -> Result<()> {
        let referenced_interface =
            ReferencedInterface::create_unified_referenced_interface_name(resolve, name, id);

        self.interface_kotlin_names.insert(
            referenced_interface.id,
            referenced_interface.name_info.kotlin_name.clone(),
        );

        // if it doesn't exist: create it as an import; if it exists: also import it
        self.generation_plan
            .interfaces
            .entry(referenced_interface)
            .and_modify(|kind| *kind = kind.also_import())
            .or_insert(OutsideKind::Imported);

        Ok(())
    }

    fn export_interface(
        &mut self,
        resolve: &Resolve,
        name: &WorldKey,
        id: InterfaceId,
        _files: &mut Files,
    ) -> Result<()> {
        let referenced_interface =
            ReferencedInterface::create_unified_referenced_interface_name(resolve, name, id);

        self.interface_kotlin_names.insert(
            referenced_interface.id,
            referenced_interface.name_info.kotlin_name.clone(),
        );

        self.generation_plan
            .interfaces
            .entry(referenced_interface)
            .and_modify(|kind| *kind = kind.also_export())
            .or_insert(OutsideKind::Exported);

        Ok(())
    }

    fn import_funcs(
        &mut self,
        resolve: &Resolve,
        world: WorldId,
        funcs: &[(&str, &Function)],
        _files: &mut Files,
    ) -> Result<()> {
        for (name, func) in funcs {
            if func.kind == FunctionKind::AsyncFreestanding {
                unimplemented!("async unimplemented");
            }

            // only add in place funcs if they're freestanding, otherwise they are part of a resource

            if func.kind == FunctionKind::Freestanding {
                self.generation_plan.in_place_funcs.push((
                    name.to_string(),
                    (*func).clone(),
                    OutsideKind::Imported,
                ));
            }
        }
        Ok(())
    }

    fn export_funcs(
        &mut self,
        resolve: &Resolve,
        world: WorldId,
        funcs: &[(&str, &Function)],
        _files: &mut Files,
    ) -> Result<()> {
        for (name, func) in funcs {
            if func.kind == FunctionKind::AsyncFreestanding {
                unimplemented!("async unimplemented");
            }

            // see import_funcs for explanation

            if func.kind == FunctionKind::Freestanding {
                self.generation_plan.in_place_funcs.push((
                    name.to_string(),
                    (*func).clone(),
                    OutsideKind::Exported,
                ));
            }
        }
        // if generate_stubs {
        //     uwriteln!(self.src, "object {interface_name}Impl {{");
        //
        //     let mut r#gen = self.interface(resolve, false, Some(interface_name.clone()));
        //     for (_name, func) in funcs.iter() {
        //         let sig = r#gen.kotlin_signature(func);
        //         uwriteln!(r#gen.r#gen.export_stubs_src, "{sig} = TODO()\n");
        //     }
        //
        //     // TODO: Generate in a separate file
        //     let object_body =  &r#gen.export_stubs_src.as_mut_string();
        // }

        Ok(())
    }

    fn import_types(
        &mut self,
        resolve: &Resolve,
        world: WorldId,
        types: &[(&str, TypeId)],
        _files: &mut Files,
    ) -> Result<()> {
        let referenced_interface = ReferencedMaybeAnonymousInterface {
            id: None,
            name_info: interface_name_from_world_name(resolve, world),
        };
        let mut r#gen = self.interface(resolve, OutsideKind::Imported, referenced_interface);
        for (name, ty) in types {
            r#gen.define_type(name, *ty);
        }
        // NOTE: r#gen.r#gen.src is the same as self.src, it just avoids borrowing problems

        // push to raw string, instead of to source, to avoid reindenting
        r#gen.r#gen.src.as_mut_string().push_str(&r#gen.src);
        r#gen
            .r#gen
            .private_src
            .as_mut_string()
            .push_str(&r#gen.private_top_level_src);
        r#gen
            .r#gen
            .export_stubs_src
            .as_mut_string()
            .push_str(&r#gen.export_stubs_src);
        Ok(())
    }

    fn finish(&mut self, resolve: &Resolve, id: WorldId, files: &mut Files) -> Result<()> {
        Self::verify_generatability(&self.generation_plan)?;

        let world = &resolve.worlds[id];

        let version = env!("CARGO_PKG_VERSION");

        let support_kt_package = format!(
            "{}.{}",
            self.opts.kotlin_package_name,
            Opts::SUPPORT_KT_SUBPACKAGE
        );
        let file_opt_ins = "@file:OptIn(kotlin.wasm.unsafe.UnsafeWasmMemoryApi::class, kotlin.wasm.ExperimentalWasmInterop::class, kotlin.wasm.unsafe.ComponentModelInternalApi::class)
@file:Suppress(\"REDUNDANT_ELSE_IN_WHEN\")\n";
        // NOTE we generate redundant else branches sometimes to be defensive
        let custom_kotlin_imports_declaration = {
            // TODO maybe do backticks for package name?
            let mut kotlin_imports = String::new();

            let kotlin_imports_vec = match &self.opts.kotlin_imports {
                Some(imports) => imports,
                None => &vec![],
            };
            for kotlin_import in kotlin_imports_vec {
                kotlin_imports.push_str("import ");
                kotlin_imports.push_str(kotlin_import);
                kotlin_imports.push_str("\n");
            }

            kotlin_imports
        };

        let file_prelude = |package: &str| {
            format!("
                {file_opt_ins}
                package {package}
                {custom_kotlin_imports_declaration}
                import {support_kt_package}.*
                import kotlin.wasm.unsafe.componentModelRealloc
            ")
        };

        let mut kt_str = Source::default();
        wit_bindgen_core::generated_preamble(&mut kt_str, version);

        uwriteln!(kt_str, "{}", file_prelude(self.opts.kotlin_package_name.as_str()));

        // move generation plan out, so that we don't borrow from self twice
        let mut generation_plan = mem::take(&mut self.generation_plan);

        for (referenced_interface, outside_kind) in generation_plan.interfaces {
            self.import_export_interface(resolve, referenced_interface, outside_kind);
        }

        if generation_plan.in_place_funcs.len() > 0 {
            // sort them, to do imports first, then exports
            generation_plan
                .in_place_funcs
                .sort_by_key(|(_, _, kind)| kind.is_exported());

            // we already know there's at least one interface function, so first()/last() exists
            // -> if the first one is exported, then there are no imports
            // -> if the last one is imported, then there are no exports

            let any_world_level_function_imports = !generation_plan
                .in_place_funcs
                .first()
                .unwrap()
                .2
                .is_exported();
            let any_world_level_function_exports = !generation_plan
                .in_place_funcs
                .last()
                .unwrap()
                .2
                .is_imported();

            let interface_name_for_world =
                interface_name_from_world_name(resolve, self.world_id.unwrap());
            let kotlin_interface_name_for_world = interface_name_for_world.kotlin_name.as_str();

            // Two interfaces, inside an outer interface
            // - the outer interface should contain types, etc., so we actually need 3 separate interface generators
            // - unfortunately, interface generators can't coexist because they mutably borrow self, so we need to do this in sequence for each generator
            // - TODO find nicer design than interface generator mutably borrowing world generator...

            // NOTE: $root seems to be the convention, see the other backends
            //       This is more important for the actual @WasmImport/@WasmExport annotations below
            //       The backslash just serves to escape it as a kotlin string, to prevent interpolation
            self.src.push_str("\n@WitInterface(\"\\$root\")\n");
            self.opts
                .maybe_push_declaration_visibility_src(&mut self.src);
            self.src.push_str(
                format!("/*external */interface {kotlin_interface_name_for_world} {{\n").as_str(),
            );

            // let mut r#gen_world = self.interface(resolve, OutsideKind::Imported, ReferencedMaybeAnonymousInterface::from(interface_name_for_world));

            let mut iterator = generation_plan.in_place_funcs.iter().peekable();
            // TODO figure out fq wit name, doesn't really exist for this case...

            {
                let mut declarations_buf = String::new();

                // TODO figure out kotlin names, might just be Imports, without the prefix
                // NOTE: see import section above for $root explanation
                let mut r#gen_imports = self.interface(
                    resolve,
                    OutsideKind::Imported,
                    ReferencedMaybeAnonymousInterface::from(InterfaceNameInfo {
                        fq_wit_name: "\\$root".to_string(),
                        kotlin_name: format!("{kotlin_interface_name_for_world}.Imports"),
                    }),
                );

                // because we're inside an outer interface, increase indent manually
                r#gen_imports.src.indent(1);
                r#gen_imports
                    .src
                    .push_str("@WitImport\ncompanion object Import : Imports {\n");

                while let Some((_, function, kind)) = iterator.peek()
                    && kind.is_imported()
                {
                    // only peek, so that the following loop can consume the same function again, if it's an export
                    iterator.next();

                    let private_src_imported_fn_name =
                        r#gen_imports.push_import_private_src_impl(function);

                    r#gen_imports.push_import_adapter_impl(
                        &function,
                        true,
                        &private_src_imported_fn_name,
                    );
                    // at the same time, collect the signatures to append them to the interface definition later
                    let kotlin_sig = r#gen_imports.kotlin_signature(function, false, false);

                    declarations_buf.push_str(&kotlin_sig);
                    declarations_buf.push_str("\n");
                }
                if any_world_level_function_imports {
                    r#gen_imports.src.push_str("}\n\ninterface Imports{\n");
                    r#gen_imports.src.push_str(declarations_buf.as_str());
                    r#gen_imports.src.push_str("}\n\n");

                    let src = r#gen_imports.src.as_str();
                    let private_src = r#gen_imports.private_top_level_src.as_str();
                    debug_assert_eq!(r#gen_imports.export_stubs_src.len(), 0);

                    self.src.as_mut_string().push_str(src);
                    self.private_src.as_mut_string().push_str(private_src);
                }
            }
            {
                let mut declarations_buf = String::new();

                // TODO can't use the .Exports suffix as the name, because we can't re-open the interface to declare the object as part of it later
                // NOTE: see import section above for $root explanation
                let mut r#gen_exports = self.interface(
                    resolve,
                    OutsideKind::Exported,
                    ReferencedMaybeAnonymousInterface::from(InterfaceNameInfo {
                        fq_wit_name: "\\$root".to_string(),
                        kotlin_name: format!("{kotlin_interface_name_for_world}Exports"),
                    }),
                );

                // because we're inside an outer interface, increase indent manually
                r#gen_exports.src.indent(1);

                while let Some((_, function, kind)) = iterator.next()
                    && kind.is_exported()
                {
                    r#gen_exports.push_export_stubs_and_private_src_impl(function);
                    // at the same time, collect the signatures to append them to the interface definition later
                    let kotlin_sig = r#gen_exports.kotlin_signature(function, false, false);

                    declarations_buf.push_str(&kotlin_sig);
                    declarations_buf.push_str("\n");
                }

                if any_world_level_function_exports {
                    // this shouldn't write anything to source itself
                    debug_assert!(r#gen_exports.src.len() == 0);

                    r#gen_exports.src.push_str("interface Exports{\n");
                    r#gen_exports.src.push_str(declarations_buf.as_str());
                    r#gen_exports.src.push_str("}\n\n");

                    let src = r#gen_exports.src.as_str();
                    let private_src = r#gen_exports.private_top_level_src.as_str();
                    let export_stubs_src = r#gen_exports.export_stubs_src.as_str();

                    let export_interface_kotlin_name =
                        r#gen_exports.referenced_interface.name_info.kotlin_name;

                    self.src.as_mut_string().push_str(src);
                    self.private_src.as_mut_string().push_str(private_src);

                    debug_assert!(export_stubs_src.len() > 0);

                    // export stubs: surround them with the correct implementation

                    let self_export_stubs_src = self.export_stubs_src.as_mut_string();

                    self.opts
                        .maybe_push_declaration_visibility_str(self_export_stubs_src);
                    self_export_stubs_src.push_str(
                        format!(
                            "object {}Impl : {}.Exports {{",
                            export_interface_kotlin_name, kotlin_interface_name_for_world
                        )
                        .as_str(),
                    );
                    self_export_stubs_src.push_str(export_stubs_src);
                    self_export_stubs_src.push_str("}\n");
                }

                self.src.push_str("}\n");
            }
        }

        // just push to the string itself, because we don't want re-indenting of what's in src
        kt_str.as_mut_string().push_str(&self.src);

        // TODO(Kotlin): Add custom section
        files.push(
            &format!("{}.kt", world.name.to_upper_camel_case()),
            kt_str.as_bytes(),
        );

        let mut private_kt_str = Source::default();
        wit_bindgen_core::generated_preamble(&mut private_kt_str, version);

        uwriteln!(private_kt_str, "{}", file_prelude(self.opts.kotlin_package_name.as_str()));
        private_kt_str.push_str(&self.private_src);
        files.push(
            &format!("Internal{}.kt", world.name.to_upper_camel_case()),
            private_kt_str.as_bytes(),
        );

        let mut write_component_support_kt = || {
            let mut support_kt_str = Source::default();

            // NOTE both of these visibility variables end with a space in case they do contain a visibility

            // overridden (user-defined) visiblity or empty
            let user_vis_or_empty = if self.opts.declaration_visibility.is_some() {
                let mut str = self
                    .opts
                    .declaration_visibility
                    .as_mut()
                    .unwrap()
                    .to_possible_value()
                    .unwrap()
                    .get_name()
                    .to_string();
                // add a space to the end, so that it looks clean in the output with either, e.g., "internal ", or ""
                str.push(' ');
                str
            } else {
                "".to_string()
            };

            // overridden (user-defined) visiblity or internal
            let user_vis_or_internal = if user_vis_or_empty.is_empty() {
                "internal ".to_string()
            } else {
                user_vis_or_empty.to_string()
            };

            let cabi_realloc_export_declaration_or_nothing = if self
                .opts
                .generate_cabi_realloc_export
            {
                format!(
                        "
                        @WasmExport
                        {user_vis_or_empty}fun cabi_realloc(ptr: Int, oldSize: Int, align: Int, newSize: Int): Int =
                            componentModelRealloc(ptr, oldSize, newSize)
"
                    )
            } else {
                "".to_string()
            };

            wit_bindgen_core::generated_preamble(&mut support_kt_str, version);
            uwriteln!(support_kt_str, "{}", file_prelude(support_kt_package.as_str()));
            uwriteln!(support_kt_str,
                "
                import kotlin.wasm.unsafe.*

            {user_vis_or_empty}class ComponentException(val value: Any?) : Throwable()

            {user_vis_or_empty}sealed interface Option<out T> {{
                class Some<T2>(val value: T2) : Option<T2>
                object None : Option<Nothing>
            }}

           /**
            * Handle to represent the underlying resource.
            * This is an internal implementation detail and should not be used directly.
            * 0 stands for a handle that does not own a rep in the RepTable.
            * This can either be a newly allocated handle, or one who's ownership was transferred out of the component in a canonical ABI owning-handle lower operation.
            */
            {user_vis_or_internal}value class ResourceHandle(internal val value: Int) {{
                companion object {{
                    const val DOES_NOT_OWN_REP = 0
                }}
            }}

            {user_vis_or_empty}abstract class WitResource: AutoCloseable{{
              internal var __handle: ResourceHandle
              internal constructor(handle: ResourceHandle) {{ __handle = handle }}
              // WIT resources are lazily added into the runtime (resource-new method) and RepTable, so initially, they don't own a rep
              protected constructor() {{ __handle = ResourceHandle(ResourceHandle.DOES_NOT_OWN_REP) }}
            }}

            {cabi_realloc_export_declaration_or_nothing}

            {user_vis_or_empty}fun MemoryAllocator.STRING_TO_MEM(s: String): Int =
                writeToLinearMemory(s.encodeToByteArray()).address.toInt()

            {user_vis_or_empty}fun STRING_FROM_MEM(addr: Int, len: Int): String =
                loadByteArray(addr.ptr, len).decodeToString()

            {user_vis_or_empty}fun MALLOC(size: Int, align: Int): Int = TODO()

            {user_vis_or_empty}val Int.ptr: Pointer
                get() = Pointer(this.toUInt())

            {user_vis_or_empty}fun Pointer.loadUByte(): UByte = loadByte().toUByte()
            {user_vis_or_empty}fun Pointer.loadUShort(): UShort = loadShort().toUShort()
            {user_vis_or_empty}fun Pointer.loadUInt(): UInt = loadInt().toUInt()
            {user_vis_or_empty}fun Pointer.loadULong(): ULong = loadLong().toULong()

            {user_vis_or_internal}fun MemoryAllocator.writeToLinearMemory(value: String): Pointer =
                writeToLinearMemory(value.encodeToByteArray())

            {user_vis_or_internal}fun loadString(addr: Pointer, size: Int): String =
                loadByteArray(addr, size).decodeToString()
            {user_vis_or_internal}fun loadByteArray(addr: Pointer, size: Int): ByteArray =
                ByteArray(size) {{ i -> (addr + i).loadByte() }}
            {user_vis_or_internal}fun MemoryAllocator.writeToLinearMemory(array: ByteArray): Pointer {{
                val pointer = allocate(array.size)
                var currentPointer = pointer
                array.forEach {{
                    currentPointer.storeByte(it)
                    currentPointer += 1
                }}
                return pointer
            }}


            {user_vis_or_empty}fun Pointer.loadFloat(): Float = Float.fromBits(loadInt())
            {user_vis_or_empty}fun Pointer.loadDouble(): Double = Double.fromBits(loadLong())
            {user_vis_or_empty}fun Pointer.storeFloat(value: Float) {{ storeInt(value.toRawBits()) }}
            {user_vis_or_empty}fun Pointer.storeDouble(value: Double) {{ storeLong(value.toRawBits()) }}

            {user_vis_or_internal}object RepTable {{
                private val list = mutableListOf<Any>();
                private var firstVacant: Int? = null
                private data class Vacant(var next: Int?)

                fun add(v: Any): Int {{
                    val rep: Int
                    if (firstVacant != null) {{
                        rep = firstVacant!!
                        firstVacant = (list[rep] as Vacant).next
                        list[rep] = v
                    }} else {{
                        rep = list.size
                        list += v;
                    }}
                    return rep
                }}

                fun get(rep: Int): Any {{
                    check(list[rep] !is Vacant)
                    return list[rep];
                }}

                fun remove(rep: Int): Any {{
                    val v = get(rep)
                    list[rep] = Vacant(firstVacant)
                    firstVacant = rep
                    return v
                }}

                override fun toString(): String {{
                    return \"RepTable(firstVacant=${{firstVacant}}, list = $list)\"
                }}
            }}

            // Annotations
            {user_vis_or_empty}annotation class WitInterface(val package_: String)
            {user_vis_or_empty}annotation class WitImport
            "
            );

            let mut tuple_counts = Vec::from_iter(&self.tuple_counts);
            tuple_counts.sort();

            for tup_size in tuple_counts {
                uwrite!(support_kt_str, "{user_vis_or_empty}class Tuple{tup_size}<");
                for i in 0..*tup_size {
                    uwrite!(support_kt_str, "T{i},");
                }
                uwrite!(support_kt_str, ">(");
                for i in 0..*tup_size {
                    uwrite!(support_kt_str, "val f{i}: T{i},");
                }
                uwriteln!(support_kt_str, ")");
            }
            files.push(
                format!("{}/ComponentSupport.kt", Opts::SUPPORT_KT_SUBPACKAGE).as_str(),
                support_kt_str.as_bytes(),
            );
        };
        write_component_support_kt();

        if self.opts.generate_stubs {
            let mut stubs_kt = Source::default();
            wit_bindgen_core::generated_preamble(&mut stubs_kt, version);
            // TODO consider different package & outdir for export stubs
            stubs_kt.push_str(&format!("package {}\n\n", self.opts.kotlin_package_name));
            stubs_kt.push_str(&self.export_stubs_src);
            files.push(
                &format!("{}Impl.kt", world.name.to_upper_camel_case()),
                stubs_kt.as_bytes(),
            );
        }

        Ok(())
    }
}

impl Kotlin {
    fn interface<'a>(
        &'a mut self,
        resolve: &'a Resolve,
        outside_kind: OutsideKind,
        referenced_interface: ReferencedMaybeAnonymousInterface,
    ) -> InterfaceGenerator<'a> {
        InterfaceGenerator {
            src: Source::default(),
            private_top_level_src: Source::default(),
            export_stubs_src: Source::default(),
            r#gen: self,
            resolve,
            referenced_interface,
            outside_kind,
        }
    }

    fn import_export_interface(
        &mut self,
        resolve: &Resolve,
        referenced_interface: ReferencedNonAnonymousInterface,
        outside_kind: OutsideKind,
    ) {
        let kotlin_name = referenced_interface.name_info.kotlin_name.clone();
        let kotlin_package = self.opts.kotlin_package_name.clone();

        let referenced_interface_id = referenced_interface.id;

        let mut r#gen = self.interface(
            resolve,
            outside_kind,
            ReferencedMaybeAnonymousInterface::from(referenced_interface),
        );

        // First define the types, because they need to exist so that the internal wit-bindgen state is correct (e.g. to track the outside_kind of a resource)

        debug_assert!(r#gen.src.is_empty());

        // because this will be inside an interface, add one level of indentation
        r#gen.src.indent(1);

        r#gen.src.push_str("// START OF TYPES\n\n");
        for (name, ty) in &resolve.interfaces[referenced_interface_id].types {
            r#gen.define_type(name, *ty);
        }
        r#gen.src.push_str("\n// END OF TYPES\n\n");

        // IMPORTANT: We don't actually want to keep the types at the start, because its a bit ugly.
        //            So take the existing src and replace it with an empty one, which will be the
        //            actual start.
        let tmp_types_src = mem::take(&mut r#gen.src);

        if outside_kind.is_imported() {
            r#gen.src.push_str(format!("@WitImport\ncompanion object Import : {kotlin_package}.{kotlin_name} {{\n// <editor-fold defaultstate=\"collapsed\" desc=\"Generated Import Code\">\n").as_str());
        }

        // TODO don't emit the companion object if there are no functions
        for (_name, func) in resolve.interfaces[referenced_interface_id].functions.iter() {
            // TODO non-freestanding
            if func.kind == FunctionKind::Freestanding {
                if outside_kind.is_imported() {
                    let private_src_imported_fn_name = r#gen.push_import_private_src_impl(func);

                    r#gen.push_import_adapter_impl(&func, true, &private_src_imported_fn_name);
                }
                if outside_kind.is_exported() {
                    // don't need to write anything to the actual source
                    r#gen.push_export_stubs_and_private_src_impl(func);
                }
            }
        }

        if outside_kind.is_imported() {
            r#gen.src.push_str("// </editor-fold>\n}\n");
        }

        r#gen.src.append_src(&tmp_types_src);

        // write all the functions again as a declaration only, after closing the companion obj
        for (_name, func) in resolve.interfaces[referenced_interface_id].functions.iter() {
            // TODO non-freestanding
            if func.kind == FunctionKind::Freestanding {
                let kotlin_sig = r#gen.kotlin_signature(func, true, false);
                r#gen.src.push_str(&kotlin_sig);
                r#gen.src.push_str("\n");
            }
        }

        // remove the extra level of indentation
        r#gen.src.deindent(1);

        let object_body = &r#gen.src.as_mut_string();
        let private_top_level_body = &r#gen.private_top_level_src.as_mut_string();
        let exports_stubs_body = &r#gen.export_stubs_src.as_mut_string();

        let wit_iface_name = r#gen.referenced_interface.name_info.fq_wit_name.as_str();

        // TODO(Kotlin): Naming of exports
        // write to the raw string to avoid reindenting
        uwriteln!(
            self.src.as_mut_string(),
            "@WitInterface(\"{wit_iface_name}\")"
        );

        self.opts
            .maybe_push_declaration_visibility_src(&mut self.src);
        uwriteln!(
            self.src.as_mut_string(),
            "/*external */interface {kotlin_name} {{\n{object_body}\n}}\n"
        );

        if outside_kind.is_exported() {
            self.opts
                .maybe_push_declaration_visibility_src(&mut self.export_stubs_src);
            uwriteln!(
                self.export_stubs_src,
                "object {kotlin_name}Impl : {kotlin_name} {{\n{exports_stubs_body}\n}}\n"
            );
        }

        // if self.opts.generate_stubs {
        //     let mut gen = self.interface(resolve, false, Some(name.to_string()));
        //     gen.interface = Some((id, name));
        //     for (_name, func) in resolve.interfaces[id].functions.iter() {
        //         if func.kind == FunctionKind::Freestanding {
        //             let sig = gen.kotlin_signature(func);
        //             uwriteln!(gen.export_stubs_src, "{sig} {{ TODO() }}");
        //         }
        //     }
        //     // TODO: Handle resources
        //
        //     // TODO: Generate in a separate file
        //     let object_body =  &gen.src.as_mut_string();
        //     uwriteln!(self.export_stubs_src, "object {name}Impl {{\n{object_body}\n}}\n");
        // }

        uwriteln!(self.private_src, "{private_top_level_body}\n");
    }

    // TODO Ideally, this most likely shouldn't exist (it's essentially another unimplemented! checker), as generally, anything that passes the wit syntax checker should generate correctly.
    //      But for the time being, it should marginally improve the user experience by providing a more informative error message.
    /// Is called in finish(), but before anything is actually done, in order to have full information about the generation plan.
    fn verify_generatability(generation_plan: &GenerationPlan) -> Result<()> {
        {
            // check that no interfaces have the same name (could e.g. be because of multiple versions)
            let set = generation_plan
                .interfaces
                .iter()
                .map(|(iface, _)| iface.name_info.kotlin_name.clone())
                .collect::<HashSet<_>>();
            if set.len() != generation_plan.interfaces.len() {
                bail!(
                    "Missing feature: Duplicate interface names found in generation plan (most likely due to multiple versions of the package)"
                );
            }
        }
        Ok(())
    }
}

struct InterfaceGenerator<'a> {
    src: Source,
    private_top_level_src: Source,
    export_stubs_src: Source,
    outside_kind: OutsideKind,
    r#gen: &'a mut Kotlin,
    resolve: &'a Resolve,
    referenced_interface: ReferencedMaybeAnonymousInterface,
}

impl<'a> wit_bindgen_core::InterfaceGenerator<'a> for InterfaceGenerator<'a> {
    fn resolve(&self) -> &'a Resolve {
        self.resolve
    }

    fn type_record(&mut self, _id: TypeId, name: &str, record: &Record, docs: &Docs) {
        self.src.push_str("\n");
        self.push_preamble_for_type(docs);
        self.src.push_str("class ");
        let name = name.to_upper_camel_case();
        self.src.push_str(&name);
        self.src.push_str("(\n");
        self.src.indent(1);
        for field in record.fields.iter() {
            self.src.push_str(kdoc(&field.docs).as_str());
            self.src.push_str("var ");
            self.src.push_str(&to_kotlin_identifier(&field.name));
            self.src.push_str(": ");
            let ty = &field.ty;
            self.src.push_str(self.type_name(ty).as_str());
            self.src.push_str(",\n");
        }
        self.src.deindent(1);
        self.src.push_str(")\n");
    }

    fn type_resource(&mut self, type_id: TypeId, name: &str, docs: &Docs) {
        assert!(
            self.outside_kind.is_exported() ^ self.outside_kind.is_imported(),
            "Exported and imported resources unsupported for now"
        );

        if self.outside_kind.is_exported() {
            // TODO once we support exporting and importing a resource, this r#gen.exported_resources needs to be reworked, because right now (resource !in exported_resources) === (resource imported); which won't hold true then
            self.r#gen.exported_resources.insert(type_id);
        }

        let camel = name.to_upper_camel_case();

        let import_module = self.referenced_interface.name_info.fq_wit_name.clone();

        let import_module = if self.outside_kind.is_imported() {
            import_module
        } else {
            format!("[export]{import_module}")
        };

        let runtime_function_prefix = self.runtime_exposed_resource_function_prefix(&type_id);

        self.private_top_level_src.push_str(&format!(
            r#"
                @kotlin.wasm.WasmImport("{import_module}", "[resource-drop]{name}")
                internal external fun {runtime_function_prefix}_drop(handle: kotlin.Int): kotlin.Unit
            "#
        ));

        if self.outside_kind.is_exported() {
            self.private_top_level_src.push_str(&format!(
                r#"
                    @kotlin.wasm.WasmImport("{import_module}", "[resource-new]{name}")
                    internal external fun {runtime_function_prefix}_new(handle: kotlin.Int): kotlin.Int

                    @kotlin.wasm.WasmImport("{import_module}", "[resource-rep]{name}")
                    internal external fun {runtime_function_prefix}_rep(handle: kotlin.Int): kotlin.Int
                "#
            ));

            // emit dtor to remove the handles from the RepTable

            // can't use Function::core_export_name because we don't have a function, so we need to mangle it ourselves
            //     TODO better solution?
            // TODO switch to new mangling as soon as it work

            // TODO this needs a runtime test

            let mangled_wit_export_name = format!(
                "{}#dtor[{}]",
                self.referenced_interface.name_info.fq_wit_name, name
            );

            let name_snake = name.to_snake_case();
            let export_fun_name = self
                .r#gen
                .names
                .tmp(&format!("__wasm_export_{name_snake}_dtor"));

            let rep_table_fqn = self.r#gen.opts.support_package_fqn("RepTable");
            let resource_handle_fqn = self.r#gen.opts.support_package_fqn("ResourceHandle");
            let wit_resource_fqn = self.r#gen.opts.support_package_fqn("WitResource");

            self.private_top_level_src.push_str(&format!(
                r#"
                    @kotlin.wasm.WasmExport("{mangled_wit_export_name}")
                    internal fun {export_fun_name}(rep: kotlin.Int) {{
                        val resource = {rep_table_fqn}.remove(rep) as {wit_resource_fqn}
                        resource.__handle = {resource_handle_fqn}({resource_handle_fqn}.DOES_NOT_OWN_REP)
                    }}
                "#
            ));
        }

        self.push_preamble_for_type(docs);
        let class_kind: &str = match self.outside_kind {
            // TODO this first case is dead code for now
            OutsideKind::Both => "open class ", // -> need ability to implement the resource, but also to construct/use it
            // -> open class: can inherit, but also construct base class instance
            OutsideKind::Imported => "class ", // -> don't need to be able to implement subclass
            OutsideKind::Exported => "abstract class ", // -> don't allow base class instances, by using an abstract class
        };
        self.src.push_str(class_kind);

        // class name and inheritance
        uwrite!(
            self.src,
            "{camel} : {}",
            self.r#gen.opts.support_package_fqn("WitResource"),
        );

        if self.outside_kind.is_exported() {
            // call super constructor
            uwrite!(self.src, "()");
        }

        uwriteln!(self.src, " {{");

        let ty = &self.resolve.types[type_id];
        let mut functions: Vec<&Function> = Vec::new();
        match ty.owner {
            TypeOwner::Interface(id) => {
                let interface = &self.resolve.interfaces[id];
                for (_, f) in &interface.functions {
                    functions.push(f);
                }
            }
            TypeOwner::World(id) => {
                let world = &self.resolve.worlds[id];
                for (_, import) in world.imports.iter() {
                    match import {
                        WorldItem::Function(f) => functions.push(f),
                        _ => {}
                    }
                }
            }
            TypeOwner::None => unimplemented!("Resource without type owner"),
        }

        if self.outside_kind.is_exported() {
            self.export_stubs_src.push_str(kdoc(docs).as_str());

            let kotlin_name = self.referenced_interface.name_info.kotlin_name.as_str();

            let mut has_constructor: bool = false;
            for f in &functions {
                match f.kind {
                    FunctionKind::Constructor(id) if id == type_id => {
                        has_constructor = true;
                    }
                    _ => {}
                }
            }
            // If exported resource doesn't have a constructor, call the primary super constructor
            // TODO adjust this based on new WitResource class
            let maybe_super_constructor_call = if has_constructor { "" } else { "()" };

            uwriteln!(
                self.export_stubs_src,
                "class {camel}Impl : {kotlin_name}.{camel}{maybe_super_constructor_call} {{"
            );
        }

        let mut has_static_functions = false;

        for f in &functions {
            match f.kind {
                FunctionKind::Method(id) | FunctionKind::Constructor(id) if id == type_id => {
                    if self.outside_kind.is_imported() {
                        let private_src_imported_fn_name = self.push_import_private_src_impl(f);

                        self.push_import_adapter_impl(&f, false, &private_src_imported_fn_name);
                    } else {
                        // TODO handle the imported and exporetd case
                        self.push_export_stubs_and_private_src_impl(f);

                        // only non-constructors can be marked abstract, constructors are implicitly abstract in an abstract class
                        // only in abstract classes, i.e. TODO only when its just an export, not export and import
                        if matches!(f.kind, FunctionKind::Constructor(_)) {
                            // TODO rethink this, but it seems that for the export case, it doesn't make sense to generate a constructor here, because it can't really do anything, by definition. We would only want to mandate the subclass to implement this constructor, but can't directly generate it ourselves
                            continue;
                        }
                        uwrite!(self.src, "abstract ");
                        uwriteln!(self.src, "{}", self.kotlin_signature(f, false, false));
                    }
                }
                FunctionKind::Static(_) => has_static_functions = true,
                _ => {}
            }
        }

        if has_static_functions {
            // TODO this interface should probably have a deduplicated name, but this really rather needs a generic solution that works for all "custom" identifiers we use that could conflict with user-defined ones

            // all static functions are inside a Statics interface, that is emitted regardless of import vs export
            uwriteln!(self.src, "interface Statics {{");
            if self.outside_kind.is_exported() {
                uwriteln!(self.export_stubs_src, "companion object : Statics {{");
            }

            functions.retain(|f| {
                match f.kind {
                    FunctionKind::Static(id) if id == type_id => {
                        uwriteln!(self.src, "{}", self.kotlin_signature(f, false, false));
                        // retain
                        true
                    }
                    _ => false,
                }
            });
            // these are now all static functions of the type_id as matched above
            let matching_static_functions = functions;

            // close interface Statics
            self.src.push_str("}\n");

            if self.outside_kind.is_imported() {
                self.src.push_str("companion object : Statics {\n");
            }

            for f in &matching_static_functions {
                if self.outside_kind.is_imported() {
                    let private_src_imported_fn_name = self.push_import_private_src_impl(f);

                    self.push_import_adapter_impl(&f, true, &private_src_imported_fn_name);
                }
                if self.outside_kind.is_exported() {
                    self.push_export_stubs_and_private_src_impl(f);
                }
            }

            if self.outside_kind.is_exported() {
                // close implementing companion object
                self.export_stubs_src.push_str("}\n\n");
            }

            if self.outside_kind.is_imported() {
                // close importing companion object
                self.src.push_str("}\n\n");
            }
        }

        uwriteln!(self.src, "");

        // these last two are implementation details, so fold them away
        uwriteln!(
            self.src,
            "// <editor-fold defaultstate=\"collapsed\" desc=\"Implementation details\">"
        );

        // provide handle constructor if its an import
        if self.outside_kind.is_imported() {
            uwriteln!(
                self.src,
                "internal constructor(handle: {}) : super(handle)",
                self.r#gen.opts.support_package_fqn("ResourceHandle"),
            );
        }

        // always override close()
        // TODO figure out if I can create a workaround for this to go in the superclass. Problem
        //      seems to be that this depends on the exact resource, right?
        //      Maybe compiler magic is the solution? If we move WitResource to stdlib?
        let resource_handle_fqn = self.r#gen.opts.support_package_fqn("ResourceHandle");
        // NOTE: cannot use uwriteln! here, because the way it splits up the arguments messes up indentation (one split ends with '{')
        self.src.push_str(
            format!("override fun close() {{ if(__handle.value != {resource_handle_fqn}.DOES_NOT_OWN_REP) {runtime_function_prefix}_drop(__handle.value); __handle = {resource_handle_fqn}({resource_handle_fqn}.DOES_NOT_OWN_REP); }}\n")
                .as_str(),
        );

        // close fold
        uwriteln!(self.src, "// </editor-fold>");

        // close class body
        self.src.push_str("}\n\n");
        if self.outside_kind.is_exported() {
            // close implementing Impl class body
            self.export_stubs_src.push_str("}\n\n");
        }
    }

    fn type_flags(&mut self, _id: TypeId, name: &str, flags: &Flags, docs: &Docs) {
        self.src.push_str("\n");
        self.push_preamble_for_type(docs);
        self.src.push_str("value class ");
        let name = name.to_upper_camel_case();
        self.src.push_str(&name);
        // TODO(Kotlin): Support underlying values smaller than Long
        self.src
            .push_str(" internal constructor(val _value: kotlin.Long) {\n");
        self.src.push_str("constructor(\n");
        for flag in flags.flags.iter() {
            uwrite!(
                self.src,
                "{}: kotlin.Boolean = false,",
                flag.name.to_lower_camel_case(),
            );
        }
        self.src.push_str("\n) : this(0L");
        for (i, flag) in flags.flags.iter().enumerate() {
            uwrite!(
                self.src,
                " or (if ({}) (1L shl {i}) else 0L)",
                flag.name.to_lower_camel_case(),
            );
        }
        self.src.push_str(")\n");
        for (i, flag) in flags.flags.iter().enumerate() {
            uwriteln!(
                self.src,
                "val {}: kotlin.Boolean get() = (_value and (1L shl {i})) != 0L",
                flag.name.to_lower_camel_case(),
            );
        }
        // TODO(Kotlin): Add toString method or allow the user to override it themselves

        self.src.push_str("}\n");
    }

    fn type_variant(&mut self, _id: TypeId, name: &str, variant: &Variant, docs: &Docs) {
        self.src.push_str("\n");

        let variant_name = name.to_upper_camel_case();

        // First: check whether any case has the same name as the variant (this is legal in wit).
        //        In that case we need to use a typealias for the variant name to avoid cyclically declaring a variant case as inheriting from itself. (`sealed interface X { object X:X }`)
        let mut variant_contains_same_name_case = false;
        for case in &variant.cases {
            let case_name = case.name.to_upper_camel_case();
            if case_name == variant_name {
                variant_contains_same_name_case = true;
                break;
            }
        }

        let variant_name_to_inherit_from = if variant_contains_same_name_case {
            let typealias_dst = self
                .r#gen
                .names
                .tmp(&format!("__{}_variant_alias__", variant_name));
            uwriteln!(
                self.src,
                "private typealias {typealias_dst} = {variant_name}"
            );

            typealias_dst
        } else {
            variant_name.clone()
        };

        self.push_preamble_for_type(docs);
        self.src.push_str("sealed interface ");
        self.src.push_str(&variant_name);
        // don't use variant_name anymore (can't move above, because it's still needed here)
        let variant_name = ();
        self.src.push_str("{ \n");
        for case in &variant.cases {
            let case_name = case.name.to_upper_camel_case();
            match &case.ty {
                None => {
                    self.src.push_str("object ");
                    self.src.push_str(case_name.as_str());
                }
                Some(ty) => {
                    self.src.push_str("class ");
                    self.src.push_str(case_name.as_str());
                    self.src.push_str("(val value: ");
                    self.src.push_str(self.type_name(ty).as_str());
                    self.src.push_str(")");
                }
            }
            self.src.push_str(" : ");
            self.src.push_str(&variant_name_to_inherit_from);
            self.src.push_str("\n");
        }
        self.src.push_str("}");
    }

    fn type_enum(&mut self, _id: TypeId, name: &str, enum_: &Enum, docs: &Docs) {
        uwrite!(self.src, "\n");
        self.push_preamble_for_type(docs);
        self.src.push_str("enum class ");
        let name = name.to_upper_camel_case();
        self.src.push_str(&name);
        self.src.push_str(" {\n");
        for case in enum_.cases.iter() {
            self.src.push_str(kdoc(&case.docs).as_str());
            self.src.push_str(case.name.to_shouty_snake_case().as_str());
            self.src.push_str(",\n");
        }
        self.src.push_str("}\n");
    }

    // Kotlin does not support nested type aliases yet, issue: https://youtrack.jetbrains.com/issue/KT-45285
    fn type_alias(&mut self, _id: TypeId, _name: &str, _ty: &Type, _docs: &Docs) {}
    fn type_tuple(&mut self, _id: TypeId, _name: &str, _tuple: &Tuple, _docs: &Docs) {}
    fn type_option(&mut self, _id: TypeId, _name: &str, _payload: &Type, _docs: &Docs) {}
    fn type_result(&mut self, _id: TypeId, _name: &str, _result: &Result_, _docs: &Docs) {}
    fn type_list(&mut self, _id: TypeId, _name: &str, _ty: &Type, _docs: &Docs) {}
    fn type_builtin(&mut self, _id: TypeId, _name: &str, _ty: &Type, _docs: &Docs) {}

    fn type_fixed_length_list(
        &mut self,
        id: TypeId,
        name: &str,
        ty: &Type,
        size: u32,
        docs: &Docs,
    ) {
        unimplemented!()
    }

    fn type_future(&mut self, id: TypeId, name: &str, ty: &Option<Type>, docs: &Docs) {
        unimplemented!()
    }

    fn type_stream(&mut self, id: TypeId, name: &str, ty: &Option<Type>, docs: &Docs) {
        unimplemented!()
    }

    fn type_map(&mut self, id: TypeId, name: &str, key: &Type, value: &Type, docs: &Docs) {
        unimplemented!()
    }
}

impl InterfaceGenerator<'_> {
    /// This refers to the prefix for functions that the host has to expose to support resources, e.g.:
    /// - a drop function to drop the resource (always)
    /// - a new function, to create a new instance of the resource (not for imported resources, as instances of imported resources cannot be created by the importer)
    /// - a rep function, to extract the resource representation from the handle (not for imported, to only expose the representation of locally-defined resources)
    fn runtime_exposed_resource_function_prefix(&self, id: &TypeId) -> String {
        let mut result = String::new();
        let is_exported = self.r#gen.exported_resources.contains(&id);
        let ty = &self.resolve.types[*id];

        debug_assert_eq!(ty.kind, TypeDefKind::Resource);

        match &ty.owner {
            TypeOwner::Interface(ty_interface_id) => {
                let kotlin_name = &self.r#gen.interface_kotlin_names[ty_interface_id];
                if is_exported {
                    uwrite!(result, "{kotlin_name}Impl");
                } else {
                    uwrite!(result, "{kotlin_name}");
                }
            }
            TypeOwner::World(_) => {
                uwrite!(result, "root");
            }
            TypeOwner::None => {}
        }

        match &ty.name {
            None => {}
            Some(name) => {
                let name = name.to_upper_camel_case();
                uwrite!(result, "_{name}");
            }
        }

        let common_prefix = "__cm_resource_abi";
        return if is_exported {
            format!("{common_prefix}_export_{result}")
        } else {
            format!("{common_prefix}_import_{result}")
        };
    }

    fn push_preamble_for_type(&mut self, docs: &Docs) {
        self.src.push_str(kdoc(docs).as_str());
        // TODO look at this again once we decide whether world-import types should be top-level or not

        // only add the visibility modifier if its a top-level type
        // its a top level type iff the world reference to the interface is by name only iff the id is none
        if self.referenced_interface.id.is_none() {
            self.r#gen
                .opts
                .maybe_push_declaration_visibility_src(&mut self.src);
        }
    }

    fn type_name(&self, ty: &Type) -> String {
        let mut name = String::new();
        self.push_type_name(ty, &mut name);
        name
    }

    fn type_id_name(&self, id: &TypeId) -> String {
        let mut name = String::new();
        self.push_type_id_name(id, &mut name);
        name
    }

    fn push_type_name(&self, ty: &Type, dst: &mut String) {
        match ty {
            Type::Bool => dst.push_str("kotlin.Boolean"),
            Type::Char => dst.push_str("kotlin.Int"), // TODO: Find a better type?
            Type::U8 => dst.push_str("kotlin.UByte"),
            Type::S8 => dst.push_str("kotlin.Byte"),
            Type::U16 => dst.push_str("kotlin.UShort"),
            Type::S16 => dst.push_str("kotlin.Short"),
            Type::U32 => dst.push_str("kotlin.UInt"),
            Type::S32 => dst.push_str("kotlin.Int"),
            Type::U64 => dst.push_str("kotlin.ULong"),
            Type::S64 => dst.push_str("kotlin.Long"),
            Type::F32 => dst.push_str("kotlin.Float"),
            Type::F64 => dst.push_str("kotlin.Double"),
            Type::String => dst.push_str("kotlin.String"),
            Type::Id(id) => self.push_type_id_name(id, dst),
            Type::ErrorContext => {
                unimplemented!()
            }
        }
    }

    fn push_type_id_name(&self, id: &TypeId, dst: &mut String) {
        let ty = &self.resolve.types[*id];
        match &ty.kind {
            TypeDefKind::Type(t) => self.push_type_name(t, dst),
            TypeDefKind::Record(_)
            | TypeDefKind::Resource
            | TypeDefKind::Flags(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Variant(_) => {
                let is_exported_resource = self.r#gen.exported_resources.contains(id);
                match &ty.owner {
                    TypeOwner::Interface(ty_interface_id) => {
                        let kotlin_name = &self.r#gen.interface_kotlin_names[ty_interface_id];
                        if is_exported_resource {
                            // this uses an unqualified name, and relies on opts.kotlin_imports to import the correct packages
                            uwrite!(dst, "{kotlin_name}Impl."); // Exported resources live only in Implementation namespace
                        } else {
                            uwrite!(
                                dst,
                                "{}.{kotlin_name}.",
                                self.r#gen.opts.kotlin_package_name
                            );
                        }
                    }
                    TypeOwner::World(_) => {
                        // TODO(KT): World fqn
                    }
                    TypeOwner::None => {}
                }

                if let Some(name) = &ty.name {
                    dst.push_str(&name.to_upper_camel_case());
                    if is_exported_resource {
                        dst.push_str("Impl")
                    }
                } else {
                    unreachable!();
                }
            }
            TypeDefKind::Tuple(tuple) => {
                match tuple.types.len() {
                    0 => {
                        dst.push_str("kotlin.Unit");
                    }
                    1 => {
                        self.push_type_name(&tuple.types[0], dst);
                    }
                    2 => {
                        dst.push_str("kotlin.Pair<");
                        self.push_type_name(&tuple.types[0], dst);
                        dst.push_str(", ");
                        self.push_type_name(&tuple.types[1], dst);
                        dst.push_str(">");
                    }
                    3 => {
                        dst.push_str("kotlin.Triple<");
                        self.push_type_name(&tuple.types[0], dst);
                        dst.push_str(", ");
                        self.push_type_name(&tuple.types[1], dst);
                        dst.push_str(", ");
                        self.push_type_name(&tuple.types[2], dst);
                        dst.push_str(">");
                    }
                    len => {
                        uwrite!(
                            dst,
                            // TupleX<
                            "{}{len}<",
                            self.r#gen.opts.support_package_fqn("Tuple")
                        );
                        for (idx, ty) in tuple.types.iter().enumerate() {
                            if idx != 0 {
                                uwrite!(dst, ", ");
                            }
                            self.push_type_name(ty, dst);
                        }
                        dst.push_str(">");
                    }
                }
            }
            TypeDefKind::Option(ty) => {
                if is_option_type(self.resolve, ty) {
                    dst.push_str(&format!(
                        // Option<
                        "{}<",
                        self.r#gen.opts.support_package_fqn("Option")
                    ));
                    self.push_type_name(ty, dst);
                    dst.push_str(">");
                } else {
                    // Non-nested options are Kotlin nullable "?" types.
                    self.push_type_name(ty, dst);
                    dst.push_str("?");
                }
            }
            TypeDefKind::Result(r) => {
                dst.push_str("kotlin.Result<");
                match &r.ok {
                    Some(ty) => self.push_type_name(ty, dst),
                    None => dst.push_str("kotlin.Unit"),
                }
                dst.push_str(">");
            }
            TypeDefKind::List(ty) => {
                dst.push_str("kotlin.collections.List<");
                self.push_type_name(ty, dst);
                dst.push_str(">");
            }
            TypeDefKind::Future(_) => unimplemented!(),
            TypeDefKind::Stream(_) => unimplemented!(),
            TypeDefKind::Handle(Handle::Own(resource)) => {
                self.push_type_name(&Type::Id(*resource), dst);
            }
            TypeDefKind::Handle(Handle::Borrow(resource)) => {
                self.push_type_name(&Type::Id(*resource), dst);
            }
            TypeDefKind::Unknown => unreachable!(),
            TypeDefKind::Map(_, _) => {
                unimplemented!()
            }
            TypeDefKind::FixedLengthList(_, _) => {
                unimplemented!()
            }
        }
    }

    fn kotlin_fun_name(&self, func: &Function) -> String {
        to_kotlin_identifier(func.item_name())
    }

    fn push_import_adapter_impl(
        &mut self,
        func: &&Function,
        annotate_method_as_override: bool,
        private_src_imported_fn_name: &String,
    ) {
        // TODO reconsider whether we want kdoc here
        self.src
            .push_str(&self.kotlin_signature(func, true, annotate_method_as_override));

        if let FunctionKind::Constructor(_) = func.kind {
            // IIFE in primary construct call
            uwrite!(
                self.src,
                ": this({}(run(fun (): kotlin.Int",
                self.r#gen.opts.support_package_fqn("ResourceHandle")
            );
        }
        self.src.push_str(" {\n");
        self.src.push_str("// <editor-fold defaultstate=\"collapsed\" desc=\"Generated Canonical ABI Adapter Code\">\n");

        self.src
            .push_str("kotlin.wasm.unsafe.withScopedMemoryAllocator { allocator ->\n");
        // because the line doesn't perfectly end with a {, need to manually increase the indent
        self.src.indent(1);

        let mut f = FunctionBindgen::new(self, &private_src_imported_fn_name, func.kind.clone());
        for (idx, param) in func.params.iter().enumerate() {
            let param = if idx == 0 && matches!(func.kind, FunctionKind::Method(_)) {
                "this".to_string()
            } else {
                to_kotlin_identifier(&*param.name)
            };
            f.locals.insert(&param).unwrap();
            f.params.push(param.clone());
        }

        abi::call(
            f.r#gen.resolve,
            AbiVariant::GuestImport,
            LiftLower::LowerArgsLiftResults,
            func,
            &mut f,
            func.kind.is_async(), // TODO async not supported yet
        );

        let FunctionBindgen { src, .. } = f;

        self.src.push_str(&String::from(src));
        // no need to manually deindent, because the line ends with a }
        self.src.push_str("}\n");
        self.src.push_str("// </editor-fold>\n");
        self.src.push_str("}\n");
        if let FunctionKind::Constructor(_) = func.kind {
            // End of IIFE in primary construct call
            self.src.push_str(")))\n");
        }
    }

    /// returns the exact name of the generated private __wasm_import_... function
    fn push_import_private_src_impl(&mut self, func: &Function) -> String {
        let sig = self.resolve.wasm_signature(AbiVariant::GuestImport, func);
        self.private_top_level_src.push_str("\n");

        uwriteln!(
            self.private_top_level_src,
            "@kotlin.wasm.WasmImport(\"{}\", \"{}\")",
            self.referenced_interface.name_info.fq_wit_name,
            func.name
        );
        let name = self.kotlin_fun_name(func);
        // TODO the .tmp call introduces non-determinism when it actually solves naming conflicts, maybe try to change that
        let import_name = self.r#gen.names.tmp(&format!("__wasm_import_{name}",));
        self.private_top_level_src
            .push_str("internal external fun ");
        self.private_top_level_src.push_str(&import_name);
        self.private_top_level_src.push_str("(");
        for (i, param) in sig.params.iter().enumerate() {
            if i > 0 {
                self.private_top_level_src.push_str(", ");
            }
            uwrite!(self.private_top_level_src, "p{i}: ");
            self.private_top_level_src.push_str(wasm_type(*param));
        }
        self.private_top_level_src.push_str("): ");
        match sig.results.len() {
            0 => self.private_top_level_src.push_str("kotlin.Unit"),
            1 => self
                .private_top_level_src
                .push_str(wasm_type(sig.results[0])),
            _ => unimplemented!("multi-value return not supported"),
        }
        self.private_top_level_src.push_str("\n");
        import_name
    }

    fn push_export_stubs_and_private_src_impl(&mut self, func: &Function) {
        let wasm_sig = self.resolve.wasm_signature(AbiVariant::GuestExport, func);

        let fq_wit_name = self.referenced_interface.name_info.fq_wit_name.as_str();
        let export_name = Self::mangle_wit_symbol_export_name(func, fq_wit_name);
        {
            let kotlin_sig = self.kotlin_signature(func, false, false);
            if !matches!(func.kind, FunctionKind::Constructor(_)) {
                // Constructor in exported abstract resource class is not needed
                uwriteln!(self.export_stubs_src, "override {kotlin_sig} {{ TODO() }}");
            } else {
                // TODO refactor/remove this, this is wrong once we have the superclass
                uwriteln!(self.export_stubs_src, "{kotlin_sig} {{ TODO() }}");
            }
        }

        uwriteln!(
            self.private_top_level_src,
            "\n@kotlin.wasm.WasmExport(\"{export_name}\")"
        );
        let export_fun_name = self.kotlin_export_fun_name(func);

        let mut f = FunctionBindgen::new(self, &export_fun_name, func.kind.clone());
        let s: &mut Source = &mut f.r#gen.private_top_level_src;
        s.push_str("fun ");
        s.push_str(&export_fun_name);
        s.push_str("(");
        for (i, param) in wasm_sig.params.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            let name = format!("p{i}");

            uwrite!(s, "{name}: ");
            s.push_str(wasm_type(*param));
            f.params.push(name);
        }
        s.push_str("): ");
        match wasm_sig.results.len() {
            0 => s.push_str("kotlin.Unit"),
            1 => s.push_str(wasm_type(wasm_sig.results[0])),
            _ => unimplemented!("multi-value return not supported"),
        }
        s.push_str(" {\n");
        if let CabiReallocFreeingStrategy::FreeAll = f.r#gen.r#gen.opts.cabi_realloc_freeing_strategy {
            s.push_str("@Suppress(\"DEPRECATION\")\nkotlin.wasm.unsafe.freeAllComponentModelReallocAllocatedMemory()\n");
        }
        s.push_str("kotlin.wasm.unsafe.withScopedMemoryAllocator { allocator ->\n");
        // because the line doesn't perfectly end with a {, need to manually increase the indent
        s.indent(1);

        // Perform all lifting/lowering and append it to our src.
        abi::call(
            f.r#gen.resolve,
            AbiVariant::GuestExport,
            LiftLower::LiftArgsLowerResults,
            func,
            &mut f,
            func.kind.is_async(), // TODO async not supported yet
        );
        let FunctionBindgen { src, .. } = f;
        self.private_top_level_src.push_str(&src);
        self.private_top_level_src.push_str("}\n}\n");

        // also check for post return function
        // NOTE: right now, we don't need a post return function,
        //       instead, we simply "free" the memory already at the end of the function, and
        //       because the freed memory is not overwritten until it's accessed again, there's "no problem";
        //       but obviously this is suboptimal.
        //       For this reason, the function is commented out at runtime at the moment.
        if abi::guest_export_needs_post_return(self.resolve, func) {
            // the parameters of the post return function are the results of the normal function
            // just give them p0 to p{n-1} names
            let param_names: Vec<_> = (0..wasm_sig.results.len())
                .map(|i| format!("p{i}"))
                .collect();
            let params_str = wasm_sig
                .results
                .iter()
                .zip(param_names.iter())
                .map(|(param, param_name)| {
                    let ty = wasm_type(*param);
                    format!("{param_name}: {ty}")
                })
                .collect::<Vec<_>>()
                .join(", ");

            let mut bindgen = FunctionBindgen::new(self, "INVALID", func.kind.clone());

            bindgen.params = param_names;

            abi::post_return(bindgen.r#gen.resolve, func, &mut bindgen);

            let postreturn_src = bindgen.src;

            uwrite!(
                self.private_top_level_src,
                r#"
                /* UNUSED
                @kotlin.wasm.WasmExport("cabi_post_{export_name}")
                fun cabi_post_{export_fun_name}({params_str}) {{
                    {}
                }}
                */
                "#,
                postreturn_src.as_str()
            );
        }
    }

    // TODO once it works, migrate to new mangling
    fn mangle_wit_symbol_export_name<'a>(func: &'a Function, fq_wit_name: &str) -> Cow<'a, str> {
        func.core_export_name(
            if fq_wit_name == "\\$root" {
                None
            } else {
                Some(fq_wit_name)
            },
            Mangling::Legacy,
        )
    }

    fn kotlin_export_fun_name(&mut self, func: &Function) -> String {
        let name = self.kotlin_fun_name(func);
        return self.r#gen.names.tmp(&format!("__wasm_export_{name}"));
    }

    fn kotlin_signature(
        &self,
        func: &Function,
        emit_kdoc: bool,
        emit_override_keyword: bool,
    ) -> String {
        let mut result = String::new();

        if emit_kdoc {
            result.push_str(kdoc(&func.docs).as_str());
        }
        if emit_override_keyword {
            result.push_str("override ");
        }

        {
            let name = self.kotlin_fun_name(func);
            // TODO still think this is wrong, as ctors are only syntactic sugar for funcs returning owning self
            if let FunctionKind::Constructor(_) = func.kind {
                result.push_str("constructor");
            } else {
                result.push_str("fun ");
                result.push_str(&name);
            }
        }

        result.push_str("(");
        for (i, param) in func.params.iter().enumerate() {
            if let FunctionKind::Method(_) = func.kind {
                if i == 0 {
                    continue;
                }
                if i > 1 {
                    result.push_str(", ");
                }
            } else {
                if i > 0 {
                    result.push_str(", ");
                }
            }
            result.push_str(&to_kotlin_identifier(&*param.name));
            result.push_str(": ");
            result.push_str(self.type_name(&param.ty).as_str());
        }
        result.push_str(")");
        if let FunctionKind::Constructor(_) = func.kind {
            return result;
        }

        match &func.result {
            None => {} // TODO explicitly return unit?
            Some(ty) => {
                result.push_str(": ");
                self.push_type_name(ty, &mut result);
            }
        }
        result
    }
}

fn kdoc(docs: &Docs) -> String {
    if let Some(docs) = &docs.contents {
        // https://kotlinlang.org/docs/kotlin-doc.html#kdoc-syntax
        format!("/**\n{docs}\n*/\n")
    } else {
        String::new()
    }
}

struct FunctionBindgen<'a, 'b> {
    r#gen: &'a mut InterfaceGenerator<'b>,
    kind: FunctionKind,
    locals: Ns,
    src: Source,
    func_to_call: &'a str,
    block_storage: Vec<Source>,
    blocks: Vec<(String, Vec<String>)>,
    payloads: Vec<String>,
    params: Vec<String>,
}

impl<'a, 'b> FunctionBindgen<'a, 'b> {
    fn new(
        r#gen: &'a mut InterfaceGenerator<'b>,
        func_to_call: &'a str,
        kind: FunctionKind,
    ) -> FunctionBindgen<'a, 'b> {
        FunctionBindgen {
            r#gen,
            kind,
            locals: Default::default(),
            src: Default::default(),
            func_to_call,
            block_storage: Vec::new(),
            blocks: Vec::new(),
            payloads: Vec::new(),
            params: Vec::new(),
        }
    }

    fn load(
        &mut self,
        ty: &str,
        offset: &ArchitectureSize,
        operands: &[String],
        results: &mut Vec<String>,
    ) {
        // TODO see listlower
        let offset_wasm32 = offset.format("4");
        results.push(format!(
            "({} + {offset_wasm32}).ptr.load{ty}()",
            operands[0]
        ));
    }

    fn load_ext(
        &mut self,
        ty: &str,
        offset: &ArchitectureSize,
        operands: &[String],
        results: &mut Vec<String>,
    ) {
        self.load(ty, offset, operands, results);
        let result = results.pop().unwrap();
        results.push(format!("{}.toInt()", result));
    }

    fn store_impl(
        &mut self,
        ty: &str,
        offset: &ArchitectureSize,
        address: &String,
        value: &String,
    ) {
        // TODO see listlower
        let offset_wasm32 = offset.format("4");
        uwriteln!(
            self.src,
            "({address} + {offset_wasm32}).ptr.store{ty}({value})"
        );
    }

    fn store(&mut self, ty: &str, offset: &ArchitectureSize, operands: &[String]) {
        self.store_impl(ty, offset, &operands[1], &operands[0])
    }

    fn store_converted(&mut self, ty: &str, offset: &ArchitectureSize, operands: &[String]) {
        let converted_value = format!("{}.to{ty}()", operands[0]);
        self.store_impl(ty, offset, &operands[1], &converted_value)
    }
}

impl Bindgen for FunctionBindgen<'_, '_> {
    type Operand = String;

    fn emit(
        &mut self,
        _resolve: &Resolve,
        inst: &Instruction<'_>,
        operands: &mut Vec<String>,
        results: &mut Vec<String>,
    ) {
        let resource_handle_fqn = self.r#gen.r#gen.opts.support_package_fqn("ResourceHandle");
        let rep_table_fqn = self.r#gen.r#gen.opts.support_package_fqn("RepTable");
        let component_exception_fqn = self
            .r#gen
            .r#gen
            .opts
            .support_package_fqn("ComponentException");
        let option_fqn = self.r#gen.r#gen.opts.support_package_fqn("Option");

        match inst {
            Instruction::GetArg { nth } => results.push(self.params[*nth].clone()),
            Instruction::I32Const { val } => results.push(val.to_string()),
            Instruction::ConstZero { tys } => {
                for ty in tys.iter() {
                    results.push(
                        match ty {
                            WasmType::I32 => "0",
                            WasmType::I64 => "0L",
                            WasmType::F32 => "0.0f",
                            WasmType::F64 => "0.0",
                            WasmType::Pointer => "0",
                            WasmType::PointerOrI64 => "0L",
                            WasmType::Length => "0",
                        }
                        .to_string(),
                    );
                }
            }

            Instruction::U8FromI32 => results.push(format!("{}.toUByte()", operands[0])),
            Instruction::S8FromI32 => results.push(format!("{}.toByte()", operands[0])),
            Instruction::U16FromI32 => results.push(format!("{}.toUShort()", operands[0])),
            Instruction::S16FromI32 => results.push(format!("{}.toShort()", operands[0])),
            Instruction::U32FromI32 => results.push(format!("{}.toUInt()", operands[0])),
            Instruction::S32FromI32 | Instruction::S64FromI64 => results.push(operands[0].clone()),
            Instruction::U64FromI64 => results.push(format!("{}.toULong()", operands[0])),

            Instruction::I32FromU8
            | Instruction::I32FromS8
            | Instruction::I32FromU16
            | Instruction::I32FromS16
            | Instruction::I32FromU32 => {
                results.push(format!("{}.toInt()", operands[0]));
            }
            Instruction::I32FromS32 | Instruction::I64FromS64 => results.push(operands[0].clone()),
            Instruction::I64FromU64 => {
                results.push(format!("{}.toLong()", operands[0]));
            }

            Instruction::CoreF32FromF32
            | Instruction::CoreF64FromF64
            | Instruction::F32FromCoreF32
            | Instruction::F64FromCoreF64 => {
                results.push(operands[0].clone());
            }

            // TODO(Kotlin): Do we need a different representation for Char?
            Instruction::CharFromI32 | Instruction::I32FromChar => {
                results.push(operands[0].clone())
            }

            Instruction::Bitcasts { casts } => {
                for (cast, op) in casts.iter().zip(operands) {
                    results.push(perform_cast(op, cast));
                }
            }

            Instruction::BoolFromI32 => results.push(format!("({} != 0)", operands[0])),
            Instruction::I32FromBool => results.push(format!("(if({}) 1 else 0)", operands[0])),

            Instruction::RecordLower { record, .. } => {
                let op = &operands[0];
                for f in record.fields.iter() {
                    results.push(format!("{op}.{}", to_kotlin_identifier(&f.name)));
                }
            }

            Instruction::RecordLift { ty, .. } => {
                let name = self.r#gen.type_name(&Type::Id(*ty));
                let mut result = format!("{name}(\n");
                for op in operands {
                    uwriteln!(result, "{},", op);
                }
                result.push_str(")");
                results.push(result);
            }

            Instruction::TupleLift { tuple, ty } => match tuple.types.len() {
                0 => {
                    results.push("kotlin.Unit".to_string());
                }
                1 => {
                    results.push(operands[0].clone());
                }
                count => {
                    let name = self.r#gen.type_name(&Type::Id(*ty));
                    self.r#gen.r#gen.tuple_counts.insert(count);
                    let mut result = format!("{name}(\n");
                    for op in operands {
                        uwriteln!(result, "{},", op);
                    }
                    result.push_str(")");
                    results.push(result);
                }
            },

            Instruction::TupleLower { tuple, .. } => {
                let op = &operands[0];
                match tuple.types.len() {
                    0 => {}
                    1 => {
                        results.push(op.clone());
                    }
                    2 => {
                        results.push(format!("{op}.first"));
                        results.push(format!("{op}.second"));
                    }
                    3 => {
                        results.push(format!("{op}.first"));
                        results.push(format!("{op}.second"));
                        results.push(format!("{op}.third"));
                    }
                    len => {
                        self.r#gen.r#gen.tuple_counts.insert(len);
                        for i in 0..len {
                            results.push(format!("{op}.f{i}"));
                        }
                    }
                }
            }

            Instruction::HandleLower { handle, .. } => {
                let (Handle::Own(ty) | Handle::Borrow(ty)) = handle;
                let is_own = matches!(handle, Handle::Own(_));
                let handle = self.locals.tmp("handle");
                let id = dealias(self.r#gen.resolve, *ty);
                let imported_function_prefix =
                    self.r#gen.runtime_exposed_resource_function_prefix(&id);
                let is_exported = self.r#gen.r#gen.exported_resources.contains(&id);
                let op = &operands[0];
                uwriteln!(self.src, "var {handle} = {op}.__handle.value;");

                if is_exported {
                    let local_rep = self.locals.tmp("localRep");
                    uwriteln!(
                        self.src,
                        // NOTE this is basically lazy init, because only when we lower a handle do we need to actually initialize the rep/add it to the rep table
                        "if ({handle} == {resource_handle_fqn}.DOES_NOT_OWN_REP) {{
                             var {local_rep} = {rep_table_fqn}.add({op});
                             {handle} = {imported_function_prefix}_new({local_rep});
                         }}
                         ",
                    );
                }

                if is_own {
                    uwriteln!(self.src, "{op}.__handle = {resource_handle_fqn}(0);",);
                }

                results.push(format!("{handle}"))
            }

            Instruction::HandleLift { handle, .. } => {
                let (Handle::Own(ty) | Handle::Borrow(ty)) = handle;
                let is_own = matches!(handle, Handle::Own(_));
                let resource = self.locals.tmp("resource");
                let id = dealias(self.r#gen.resolve, *ty);
                let imported_function_prefix =
                    self.r#gen.runtime_exposed_resource_function_prefix(&id);
                let is_exported = self.r#gen.r#gen.exported_resources.contains(&id);
                let op = &operands[0];
                let resource_type_name = self.r#gen.type_name(&Type::Id(*ty));

                if is_exported {
                    if is_own {
                        // we're getting ownership (back, in case we transferred it before)
                        uwriteln!(self.src,
                            "val {resource} = {rep_table_fqn}.get({imported_function_prefix}_rep({op})) as {resource_type_name}
                                 {resource}.__handle = {resource_handle_fqn}({op})
                            ",
                        );
                    } else {
                        uwriteln!(
                            self.src,
                            "val {resource} = {rep_table_fqn}.get({op}) as {resource_type_name}",
                        );
                    }
                } else {
                    if let FunctionKind::Constructor(_) = self.kind {
                        // Imported CM constructor return raw handle, it
                        // is then wrapped inside generated class constructor
                        uwriteln!(self.src, "val {resource} = {op}");
                    } else {
                        uwriteln!(
                            self.src,
                            "val {resource} = {resource_type_name}({resource_handle_fqn}({op}))",
                        )
                        // TODO: Drop this resource at the end of the function
                    }
                }
                results.push(resource);
            }

            Instruction::FlagsLower { flags, .. } => {
                let value = format!("{}._value", operands[0]);
                match flags.repr() {
                    FlagsRepr::U8 | FlagsRepr::U16 | FlagsRepr::U32(1) => {
                        results.push(format!("{value}.toInt()"))
                    }
                    FlagsRepr::U32(2) => {
                        let tmp = self.locals.tmp("flags");
                        uwriteln!(self.src, "val {tmp} = {value}");
                        results.push(format!("{tmp}.toInt()"));
                        results.push(format!("({tmp} ushr 32).toInt()"));
                    }
                    FlagsRepr::U32(size) => {
                        unimplemented!(
                            "sizes more than 2 are not supported for FlagsRepr::U32(size={size})"
                        )
                    }
                }
            }
            Instruction::FlagsLift { flags, ty, .. } => {
                let class_name = self.r#gen.type_name(&Type::Id(*ty));
                let op0 = &operands[0];
                match flags.repr() {
                    FlagsRepr::U8 | FlagsRepr::U16 | FlagsRepr::U32(1) => {
                        results.push(format!("{class_name}({op0}.toLong())"))
                    }

                    FlagsRepr::U32(2) => {
                        let op1 = &operands[1];
                        results.push(format!("{class_name}(({op0}.toLong() and 0xffffffffL) or ({op1}.toLong() shl 32))"));
                    }
                    FlagsRepr::U32(size) => {
                        unimplemented!(
                            "sizes more than 2 are not supported for FlagsRepr::U32(size={size})"
                        )
                    }
                }
            }

            Instruction::VariantPayloadName => {
                let payload = self.locals.tmp("payload");
                results.push(payload.clone());
                self.payloads.push(payload);
            }

            Instruction::VariantLower {
                variant,
                results: result_types,
                ty,
                ..
            } => {
                self.src.push_str("// VariantLower START\n");

                let blocks = self
                    .blocks
                    .drain(self.blocks.len() - variant.cases.len()..)
                    .collect::<Vec<_>>();
                let payloads = self
                    .payloads
                    .drain(self.payloads.len() - variant.cases.len()..)
                    .collect::<Vec<_>>();

                let mut variant_results = Vec::with_capacity(result_types.len());
                for ty in result_types.iter() {
                    let name = self.locals.tmp("variant");
                    let wasm_type_name = wasm_type(*ty);
                    results.push(name.clone());
                    uwriteln!(self.src, "val {name}: {wasm_type_name}");
                    variant_results.push(name);
                }

                let op0 = &operands[0];

                let op0_name = self.locals.tmp("x");

                let variant_class_name = self.r#gen.type_id_name(ty);

                uwriteln!(self.src, "when (val {op0_name} = {op0}) {{");
                for ((case, (block, block_results)), payload) in
                    variant.cases.iter().zip(blocks).zip(payloads)
                {
                    let case_class_name = case.name.to_upper_camel_case();
                    uwriteln!(self.src, "is {variant_class_name}.{case_class_name} -> {{");
                    if case.ty.is_some() {
                        uwriteln!(self.src, "val {payload} = {op0_name}.value");
                    }
                    self.src.push_str(&block);
                    for (name, result) in variant_results.iter().zip(&block_results) {
                        uwriteln!(self.src, "{} = {};", name, result);
                    }
                    self.src.push_str("}\n");
                }
                self.src.push_str("else -> error(\"unreachable\")\n");
                self.src.push_str("}\n");
                self.src.push_str("// VariantLower END\n");
            }

            Instruction::VariantLift { variant, ty, .. } => {
                self.src.push_str("// VariantLift START.\n");

                let blocks = self
                    .blocks
                    .drain(self.blocks.len() - variant.cases.len()..)
                    .collect::<Vec<_>>();

                let variant_class_name = self.r#gen.type_id_name(ty);
                let result = self.locals.tmp("variant");
                let op0 = &operands[0];
                uwriteln!(self.src, "val {result} = when ({op0}) {{");
                for (i, (case, (block, block_results))) in
                    variant.cases.iter().zip(blocks).enumerate()
                {
                    let case_class_name = case.name.to_upper_camel_case();
                    let case_class_qualified_name =
                        format!("{variant_class_name}.{case_class_name}");

                    uwriteln!(self.src, "{} -> {{", i);
                    self.src.push_str(&block);
                    match case.ty {
                        None => {
                            // object case
                            assert_eq!(block_results.len(), 0);
                            uwriteln!(self.src, "{case_class_qualified_name}")
                        }
                        Some(_) => {
                            // class with single property case
                            assert_eq!(block_results.len(), 1);
                            let block_result = &block_results[0];
                            uwriteln!(self.src, "{case_class_qualified_name}({block_result})")
                        }
                    }
                    uwriteln!(self.src, "}}");
                }
                self.src.push_str("else -> error(\"unreachable\")\n");
                self.src.push_str("}\n");
                results.push(result);
                self.src.push_str("// VariantLift END\n");
            }

            Instruction::OptionLower {
                results: result_types,
                payload,
                ..
            } => {
                let (mut some, some_results) = self.blocks.pop().unwrap();
                let (mut none, none_results) = self.blocks.pop().unwrap();
                let some_payload = self.payloads.pop().unwrap();
                let _none_payload = self.payloads.pop().unwrap();

                for (i, ty) in result_types.iter().enumerate() {
                    let wasm_ty = wasm_type(*ty);
                    let name = self.locals.tmp("option");
                    results.push(name.clone());
                    uwriteln!(self.src, "val {name}: {wasm_ty}");
                    let some_result = &some_results[i];
                    uwriteln!(some, "{name} = {some_result}");
                    let none_result = &none_results[i];
                    uwriteln!(none, "{name} = {none_result}");
                }

                let op0 = &operands[0];

                let option_name = self.locals.tmp("option");
                if is_option_type(self.r#gen.resolve, payload) {
                    self.src.push_str(
                        format!(
                            "\
                    val {option_name} = {op0}
                    if ({option_name} is {option_fqn}.Some) {{
                        val {some_payload} = {option_name}.value
                        {some}}} else {{
                        {none}}}
                    ",
                        )
                        .as_str(),
                    );
                } else {
                    self.src.push_str(
                        format!(
                            "\
                    val {some_payload} = {op0}
                    if ({some_payload} != null) {{
                        {some}}} else {{
                        {none}}}
                    "
                        )
                        .as_str(),
                    );
                }
            }

            Instruction::OptionLift { payload, .. } => {
                self.src.push_str("// OptionLift start\n");
                let (some, some_results) = self.blocks.pop().unwrap();
                let (none, none_results) = self.blocks.pop().unwrap();
                assert_eq!(none_results.len(), 0);
                assert_eq!(some_results.len(), 1);

                let op0 = &operands[0];
                let some_result = &some_results[0];
                let result = self.locals.tmp("option");

                if is_option_type(self.r#gen.resolve, payload) {
                    uwriteln!(
                        self.src,
                        "val {result} = if ({op0} == 1) {{
                            {some} {option_fqn}.Some({some_result})
                        }} else {{
                            {none} {option_fqn}.None
                        }}"
                    );
                } else {
                    uwriteln!(
                        self.src,
                        "val {result} = if ({op0} == 1) {{
                            {some} {some_result}
                        }} else {{
                            {none} null
                        }}"
                    );
                }

                results.push(result);
                self.src.push_str("// OptionLift end\n");
            }

            Instruction::ResultLower {
                results: result_types,
                result,
                ..
            } => {
                let (mut err, err_results) = self.blocks.pop().unwrap();
                let (mut ok, ok_results) = self.blocks.pop().unwrap();
                let err_payload = self.payloads.pop().unwrap();
                let ok_payload = self.payloads.pop().unwrap();

                for (i, ty) in result_types.iter().enumerate() {
                    let wasm_ty = wasm_type(*ty);
                    let name = self.locals.tmp("result");
                    results.push(name.clone());

                    uwriteln!(self.src, "val {name}: {wasm_ty}");
                    let ok_result = &ok_results[i];
                    uwriteln!(ok, "{name} = {ok_result};");
                    let err_result = &err_results[i];
                    uwriteln!(err, "{name} = {err_result};");
                }

                let op0 = &operands[0];
                let bind_ok = if result.ok.is_some() {
                    format!("val {ok_payload} = {op0}.getOrThrow()!!\n")
                } else {
                    String::new()
                };
                let bind_err = if let Some(err_ty) = &result.err {
                    let err_kt_ty_name = self.r#gen.type_name(err_ty);
                    format!(
                        "val {err_payload} = ({op0}.exceptionOrNull() as {component_exception_fqn}).value as {err_kt_ty_name}\n",
                    )
                } else {
                    String::new()
                };

                uwrite!(
                    self.src,
                    "\
                    if ({op0}.isFailure) {{
                        {bind_err}\
                        {err}\
                    }} else {{
                        {bind_ok}\
                        {ok}\
                    }}
                    "
                );
            }

            Instruction::ResultLift { result, ty, .. } => {
                let (mut err, err_results) = self.blocks.pop().unwrap();
                assert_eq!(err_results.len(), result.err.is_some() as usize);
                let (mut ok, ok_results) = self.blocks.pop().unwrap();
                assert_eq!(ok_results.len(), result.ok.is_some() as usize);

                if err.len() > 0 {
                    err.push_str("\n");
                }
                if ok.len() > 0 {
                    ok.push_str("\n");
                }

                let op0 = &operands[0];
                let result_tmp = self.locals.tmp("result");

                let kt_result_type: String = self.r#gen.type_name(&Type::Id(*ty)).clone();
                debug_assert!(kt_result_type.starts_with("kotlin.Result"));
                let type_arguments = kt_result_type.strip_prefix("kotlin.Result").unwrap();
                let ok_result = if result.ok.is_some() {
                    let ok_result = &ok_results[0];
                    format!("kotlin.Result.success{type_arguments}({ok_result})")
                } else {
                    format!("kotlin.Result.success{type_arguments}(Unit)")
                };

                let err_result = if let Some(_) = result.err.as_ref() {
                    let err_result = &err_results[0];
                    format!(
                        "kotlin.Result.failure{type_arguments}({component_exception_fqn}({err_result}))"
                    )
                } else {
                    format!(
                        "kotlin.Result.failure{type_arguments}({component_exception_fqn}(kotlin.Unit))"
                    )
                };

                uwriteln!(
                    self.src,
                    "val {result_tmp} = if ({op0} == 0) {{
                        {ok} {ok_result}
                    }} else {{
                        {err} {err_result}
                    }}"
                );
                results.push(result_tmp);
            }

            Instruction::EnumLower { .. } => results.push(format!("{}.ordinal", operands[0])),
            Instruction::EnumLift { ty, .. } => {
                let op0 = &operands[0];
                let enum_class_name = self.r#gen.type_name(&Type::Id(*ty)).clone();
                results.push(format!("{enum_class_name}.values()[{op0}]"));
            }

            Instruction::ListCanonLower { .. } | Instruction::ListCanonLift { .. } => {
                unreachable!("Kotlin Lists are non-canonical")
            }

            Instruction::StringLower { .. } => {
                let op = &operands[0];
                let ptr = self.locals.tmp("ptr");
                let len = self.locals.tmp("len");
                let bytearray = self.locals.tmp("bytearray");

                // TODO(Kotlin): Post-return cleanup
                uwriteln!(
                    self.src,
                    "
                    val {bytearray} = {op}.encodeToByteArray()
                    val {len} = {bytearray}.size
                    val {ptr} = allocator.writeToLinearMemory({bytearray}).address.toInt()
                    "
                );

                results.push(format!("{ptr}"));
                results.push(format!("{len}"));
            }
            Instruction::StringLift { .. } => {
                let ptr = &operands[0];
                let len = &operands[1];
                if let CabiReallocFreeingStrategy::FreeIndividually = self.r#gen.r#gen.opts.cabi_realloc_freeing_strategy {
                    results.push(format!(
                        // also free the memory allocated by the host for the string
                        // `val _ =` discards the result, because Kotlin 2.5 reports an unused return value
                        "{}({ptr}, {len}).also{{\nval _ = componentModelRealloc({ptr}, {len}, 0)\n}}",
                        self.r#gen.r#gen.opts.support_package_fqn("STRING_FROM_MEM")
                    ));
                }else{
                    results.push(format!("{}({ptr}, {len})", self.r#gen.r#gen.opts.support_package_fqn("STRING_FROM_MEM")));
                }
            }

            Instruction::ListLower { element, .. } => {
                let (body, _) = self.blocks.pop().unwrap();

                let op = &operands[0];
                let size_wasm32 = self.r#gen.r#gen.sizes.size(element).format("4"); // assuming 4 as the pointer size
                let align_wasm32 = self.r#gen.r#gen.sizes.align(element).align_wasm32();
                let address = self.locals.tmp("address");
                let iter = self.locals.tmp("iter");
                let index = self.locals.tmp("index");

                // TODO think about wasm32 vs 64

                uwrite!(
                    self.src,
                    "
                    val {address} = allocator.allocate({op}.size * {size_wasm32} /*, align_wasm32={align_wasm32}*/).address.toInt()
                    for ({iter} in {op}.withIndex()) {{
                        val {index} = {iter}.index
                        val el = {iter}.value
                        val base = {address} + ({index} * {size_wasm32})
                        {body}
                    }}
                    "
                );

                results.push(address);
                results.push(format!("{op}.size"));
            }

            Instruction::ListLift { element, .. } => {
                let (body, block_results) = self.blocks.pop().unwrap();
                let address = &operands[0];
                let length = &operands[1];
                let list = self.locals.tmp("list");
                let ty = self.r#gen.type_name(element);
                // TODO see listlower
                let size_wasm32 = self.r#gen.r#gen.sizes.size(element).format("4");
                let index = self.locals.tmp("i");

                let result = &block_results[0];

                // TODO(Kotlin): Primitive array types
                uwrite!(
                    self.src,
                    "
                    val {list} = kotlin.collections.ArrayList<{ty}>({length})
                    for ({index} in 0 until {length}) {{
                        val base = ({address}) + ({index} * {size_wasm32})
                        {body}
                        {list}.add({result})
                    }}
                    "
                );

                // also free the memory allocated by the host for the list
                if let CabiReallocFreeingStrategy::FreeIndividually = self.r#gen.r#gen.opts.cabi_realloc_freeing_strategy {
                    results.push(format!("{list}.also{{\nval _ = componentModelRealloc({address}, {length} * {size_wasm32}, 0)\n}}"));
                }else{
                    results.push(list);
                }
            }
            // TODO(Kotlin): Reserve this names
            Instruction::IterElem { .. } => results.push("el".to_string()),
            Instruction::IterBasePointer => results.push("base".to_string()),

            Instruction::CallWasm { sig, .. } => {
                match sig.results.len() {
                    0 => {}
                    1 => {
                        let ret = self.locals.tmp("ret");
                        let ty = wasm_type(sig.results[0]);
                        uwrite!(self.src, "val {ret}: {ty} = ");
                        results.push(ret);
                    }
                    _ => unimplemented!(),
                }

                self.src.push_str(self.func_to_call);
                self.src.push_str("(");
                for (i, op) in operands.iter().enumerate() {
                    if i > 0 {
                        self.src.push_str(", ");
                    }
                    self.src.push_str(op);
                }
                self.src.push_str(")\n");
                if let CabiReallocFreeingStrategy::FreeAll = self.r#gen.r#gen.opts.cabi_realloc_freeing_strategy {
                    self.src.push_str(
                        "@Suppress(\"DEPRECATION\")\nkotlin.wasm.unsafe.freeAllComponentModelReallocAllocatedMemory();\n",
                    );
                }
            }

            Instruction::CallInterface { func, async_ } => {
                // TODO async
                if *async_ {
                    unimplemented!("async unimplemented");
                }
                let (assignment, destructure) = match func.result {
                    None => (String::new(), String::new()),
                    Some(ty) => {
                        let ty_str = self.r#gen.type_name(&ty);
                        let result = self.locals.tmp("result");
                        let assignment = format!("val {result}: {ty_str} = ");
                        results.push(result);
                        (assignment, String::new())
                    } /*
                      count => {
                          self.r#gen.r#gen.tuple_counts.insert(count);
                          let result = self.locals.tmp("result");
                          let assignment = format!("val {result} = ");

                          let destructure = func
                              .results
                              .iter_types()
                              .enumerate()
                              .map(|(index, ty)| {
                                  let ty = self.r#gen.type_name(ty);
                                  let my_result = self.locals.tmp("result");
                                  let assignment = format!("val {my_result}: {ty} = {result}.f{index}");
                                  results.push(my_result);
                                  assignment
                              })
                              .collect::<Vec<_>>()
                              .join("\n");

                          (assignment, destructure)
                      }
                       */
                };

                let called_interface_kotlin_name = format!(
                    "{}Impl",
                    &self.r#gen.referenced_interface.name_info.kotlin_name
                );
                let name = self.r#gen.kotlin_fun_name(func);

                uwrite!(self.src, "{assignment}");
                match func.kind {
                    FunctionKind::Freestanding => {
                        let args = operands.join(", ");
                        uwriteln!(self.src, "{called_interface_kotlin_name}.{name}({args})");
                    }
                    FunctionKind::Method(_) => {
                        let receiver_arg = operands[0].clone();
                        let regular_args = operands[1..].to_vec().join(", ");
                        uwriteln!(self.src, "{receiver_arg}.{name}({regular_args})");
                    }
                    FunctionKind::Static(resource_type) => {
                        let args = operands.join(", ");
                        let resource_class_name = self.r#gen.type_id_name(&resource_type);
                        uwriteln!(self.src, "{resource_class_name}.{name}({args})");
                    }
                    FunctionKind::Constructor(resource_type) => {
                        let resource_class_name = self.r#gen.type_id_name(&resource_type);
                        let args = operands.join(", ");
                        uwriteln!(self.src, "{resource_class_name}({args})");
                    }
                    FunctionKind::AsyncFreestanding
                    | FunctionKind::AsyncMethod(_)
                    | FunctionKind::AsyncStatic(_) => unimplemented!("async"),
                    FunctionKind::Getter
                    | FunctionKind::Setter
                    | FunctionKind::MethodGetter(_)
                    | FunctionKind::MethodSetter(_)
                    | FunctionKind::StaticGetter(_)
                    | FunctionKind::StaticSetter(_) => unimplemented!("accessors"),
                }
                uwriteln!(self.src, "{destructure}");
            }
            Instruction::Return { amt, .. } => match *amt {
                0 => (),
                1 => uwriteln!(self.src, "return {}", operands[0]),
                count => {
                    let results = operands.join(", ");
                    self.r#gen.r#gen.tuple_counts.insert(count);
                    uwriteln!(
                        self.src,
                        "return {}.Tuple{count}({results})",
                        self.r#gen.r#gen.opts.kotlin_package_name
                    )
                }
            },

            Instruction::I32Load { offset }
            | Instruction::PointerLoad { offset }
            | Instruction::LengthLoad { offset } => self.load("Int", offset, operands, results),
            Instruction::I64Load { offset } => self.load("Long", offset, operands, results),
            Instruction::F32Load { offset } => self.load("Float", offset, operands, results),
            Instruction::F64Load { offset } => self.load("Double", offset, operands, results),
            Instruction::I32Load8U { offset } => self.load_ext("UByte", offset, operands, results),
            Instruction::I32Load8S { offset } => self.load_ext("Byte", offset, operands, results),
            Instruction::I32Load16U { offset } => {
                self.load_ext("UShort", offset, operands, results)
            }
            Instruction::I32Load16S { offset } => self.load_ext("Short", offset, operands, results),
            Instruction::I32Store { offset }
            | Instruction::PointerStore { offset }
            | Instruction::LengthStore { offset } => self.store("Int", offset, operands),
            Instruction::I64Store { offset } => self.store("Long", offset, operands),
            Instruction::F32Store { offset } => self.store("Float", offset, operands),
            Instruction::F64Store { offset } => self.store("Double", offset, operands),
            Instruction::I32Store8 { offset } => self.store_converted("Byte", offset, operands),
            Instruction::I32Store16 { offset } => self.store_converted("Short", offset, operands),

            Instruction::GuestDeallocate { .. } => {
                uwriteln!(self.src, "// GuestDeallocate({})", operands[0]);
            }
            Instruction::GuestDeallocateString => {
                uwriteln!(
                    self.src,
                    "// GuestDeallocateString(len={}, ptr={})",
                    operands[1],
                    operands[0]
                );
            }
            Instruction::GuestDeallocateVariant { blocks } => {
                let blocks = self
                    .blocks
                    .drain(self.blocks.len() - blocks..)
                    .collect::<Vec<_>>();

                uwriteln!(self.src, "// GuestDeallocateVariant(tag={})", operands[0]);

                for (i, (block, results)) in blocks.into_iter().enumerate() {
                    assert!(results.is_empty());
                    uwriteln!(self.src, "// -- GuestDeallocateVariant case: {} ", i);
                    self.src.push_str(&block);
                }
            }
            Instruction::GuestDeallocateList { .. } => {
                let (body, _) = self.blocks.pop().unwrap();
                uwriteln!(
                    self.src,
                    "// GuestDeallocateList(len={}, ptr={})",
                    operands[1],
                    operands[0]
                );
                uwrite!(self.src, "{body}");
            }

            // i => unimplemented!("{:?}", i),
            Instruction::FixedLengthListLift { .. }
            | Instruction::FixedLengthListLower { .. }
            | Instruction::FixedLengthListLowerToMemory { .. }
            | Instruction::FixedLengthListLiftFromMemory { .. } => {
                unimplemented!("FixedLengthList")
            }
            Instruction::FutureLower { .. }
            | Instruction::FutureLift { .. }
            | Instruction::AsyncTaskReturn { .. } => unimplemented!("async"),
            Instruction::MapLift { .. }
            | Instruction::MapLower { .. }
            | Instruction::IterMapKey { .. }
            | Instruction::IterMapValue { .. }
            | Instruction::GuestDeallocateMap { .. } => unimplemented!("Map"),
            Instruction::StreamLower { .. }
            | Instruction::StreamLift { .. }
            | Instruction::ErrorContextLower
            | Instruction::ErrorContextLift
            | Instruction::Malloc { .. }
            | Instruction::DropHandle { .. } => unimplemented!(),
            Instruction::Flush { amt } => {
                // TODO not sure this is right, this is from the "other" rebase: https://github.com/Kotlin/wit-bindgen/pull/1/changes/a175db3d9c54c715fa6ccb713b5bdfa901cca21e#diff-099a6665acb2a63446a1f595cc2d6be28c15da4e0c37bfea976ebd52648aeccfR1861-R1863
                results.extend(operands.iter().take(*amt).cloned());
            }
        }
    }

    fn return_pointer(&mut self, size: ArchitectureSize, align: Alignment) -> String {
        // TODO see listlower
        let size_wasm32 = size.format("4");
        let align = align.align_wasm32();
        let ptr = self.locals.tmp("ptr");
        uwriteln!(
            self.src,
            "val {ptr} = /* RETURN_ADDRESS_ALLOC(size_wasm32={size_wasm32}, align={align})*/ allocator.allocate({size_wasm32}).address.toInt()"
        );
        ptr
    }

    fn push_block(&mut self) {
        let prev = mem::take(&mut self.src);
        self.block_storage.push(prev);
    }

    fn finish_block(&mut self, operands: &mut Vec<String>) {
        let to_restore = self.block_storage.pop().unwrap();
        let src = mem::replace(&mut self.src, to_restore);
        self.blocks.push((src.into(), mem::take(operands)));
    }

    fn sizes(&self) -> &SizeAlign {
        &self.r#gen.r#gen.sizes
    }

    fn is_list_canonical(&self, _: &Resolve, _: &Type) -> bool {
        false
    }
}

fn perform_cast(op: &String, cast: &Bitcast) -> String {
    match cast {
        Bitcast::I32ToF32 => format!("kotlin.Float.fromBits({op})"),
        Bitcast::I64ToF32 => format!("kotlin.Float.fromBits({op}.toInt())"),
        Bitcast::I64ToF64 => format!("kotlin.Double.fromBits({op})"),
        Bitcast::F32ToI32 | Bitcast::F64ToI64 => format!("{op}.toRawBits()"),
        Bitcast::F32ToI64 => format!("{op}.toRawBits().toLong()"),
        Bitcast::I32ToI64 => format!("{op}.toLong()"),
        Bitcast::I64ToI32 => format!("{op}.toInt()"),
        Bitcast::None => op.to_string(),
        Bitcast::I32ToP
        | Bitcast::PToI32
        | Bitcast::LToP
        | Bitcast::I32ToL
        | Bitcast::LToI32
        | Bitcast::PToL => format!("{op}"),

        Bitcast::I64ToP64 | Bitcast::P64ToI64 => format!("{op}"),

        Bitcast::LToI64 | Bitcast::PToP64 => format!("({op}).toLong()"),
        Bitcast::I64ToL | Bitcast::P64ToP => format!("({op}).toInt()"),

        Bitcast::Sequence(sequence) => {
            let [first, second] = &**sequence;
            perform_cast(&perform_cast(op, first), second)
        }
    }
}

fn wasm_type(ty: WasmType) -> &'static str {
    match ty {
        WasmType::I32 => "kotlin.Int",
        WasmType::I64 => "kotlin.Long",
        WasmType::F32 => "kotlin.Float",
        WasmType::F64 => "kotlin.Double",
        WasmType::Pointer => "kotlin.Int",
        WasmType::PointerOrI64 => "kotlin.Long",
        WasmType::Length => "kotlin.Int",
    }
}

pub fn is_option_type(resolve: &Resolve, ty: &Type) -> bool {
    match ty {
        Type::Id(id) => match resolve.types[*id].kind {
            TypeDefKind::Option(_) => true,
            _ => false,
        },
        _ => false,
    }
}

pub fn to_kotlin_identifier(name: &str) -> String {
    match name {
        // TODO use `` instead of appending '_'? a bit more idiomatic, but a bit less usable
        // Escape Kotlin keywords
        // Source: https://kotlinlang.org/docs/keyword-reference.html#hard-keywords
        "as" | "break" | "class" | "continue" | "do" | "else" | "false" | "for" | "fun" | "if"
        | "in" | "interface" | "is" | "null" | "object" | "package" | "return" | "super"
        | "this" | "throw" | "true" | "try" | "typealias" | "typeof" | "val" | "var" | "when"
        | "while" => name.to_owned() + "_",
        // ret and err needs to be escaped because they are used as
        //  variable names for option and result flattening.
        "ret" => "ret_".into(),
        "err" => "err_".into(),
        s => s.to_lower_camel_case(),
    }
}

/// This differs from resolve.name_world_key(key) in that that one returns the wit kotlin_name of the interface, whereas we need the kotlin kotlin_name
fn kotlin_interface_name_from_world_key(resolve: &Resolve, key: &WorldKey) -> String {
    match key {
        WorldKey::Name(n) => n.to_string().to_upper_camel_case(),
        WorldKey::Interface(inner_id) => {
            // TODO is there any case where this unwrap can fail?
            resolve.interfaces[*inner_id]
                .name
                .clone()
                .unwrap()
                .to_upper_camel_case()
        }
    }
}

/// for types or functions declared directly inside a world, we still need an interface name, to export them to an appropriate kotlin interface
fn interface_name_from_world_name(resolve: &Resolve, world: WorldId) -> InterfaceNameInfo {
    let world_name = resolve.worlds[world].name.as_str();
    // other options would be in-place, or world-level functions. But given that $root seems to be the accepted namespace, this makes sense:
    let iface_name = format!("{}-root-functions", world_name);
    // TODO not sure if the fqwit name really makes sense here, lets see
    InterfaceNameInfo {
        kotlin_name: iface_name.to_upper_camel_case(),
        fq_wit_name: iface_name,
    }
}

/// resolve.interfaces contains every interface once per import/export.
/// However, we want one unified interface id for both.
/// This can be achieved by accessing the package of the interface, and getting the interface from its list of interfaces, which is deduplicated by kotlin_name, and thus has each interface exactly once, even if it is imported and exported
fn unify_interface_id_by_package(resolve: &Resolve, original_id: InterfaceId) -> InterfaceId {
    let package = resolve.interfaces[original_id].package;
    if let None = package {
        // TODO think about the implications of this. It should be correct, because there's no way to reference this same iface twice (for import and export) anyway
        return original_id;
    }
    let package = package.unwrap();

    let original_iface_name = &resolve.interfaces[original_id].name;
    if let None = original_iface_name {
        // TODO probably same as above
        return original_id;
    }
    let original_iface_name = original_iface_name.as_ref().unwrap();

    resolve.packages[package].interfaces[original_iface_name]
}
