//! SDT 脚本虚拟机子系统：
//! - `opcode_table`：全量 472 条 EXE OpCode 参数规格表；
//! - `sdt`：SDT 二进制解析与确定性 CFG 逻辑索引器；
//! - `expr`：变量域（持久/瞬态隔离）、`math_expr`/`cond_expr` 求值器与 `StrPrintf`；
//! - `engine`：221 条实测 OpCode 全覆盖解释器、32 协程池与显式 `WaitState`；
//! - `catalog`：加载期画廊/回想/BGM 静态目录扫描与无损全解锁查询视图。

pub mod catalog;
pub mod engine;
pub mod expr;
pub mod opcode_table;
pub mod sdt;

pub use catalog::{
    BgmEntry, BgmView, GalleryCategory, GalleryGroup, GalleryGroupView, GalleryItem,
    GalleryItemView, GameCatalog, RecollectionEntry, RecollectionView,
};
pub use engine::{
    is_opcode_implemented, CallFrame, ChoiceItem, CoroutineSlot, DialogueState, TickReport,
    UiModalKind, VmEngine, VmStepHook, WaitState, MAX_CALL_STACK_DEPTH, MAX_COROUTINES,
};
pub use expr::VmVars;
pub use opcode_table::{lookup_opcode, OpcodeSpec, ParamKind, OPCODE_SPECS};
pub use sdt::{DecodedArg, DecodedInsn, IntBank, IntLVal, IntVal, SdtScript, StrBank, StrLVal, StrVal};
