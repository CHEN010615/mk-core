#[derive(uniffi::Object)]
pub struct GroupService {
    sh: Arc<Shared>,
}

fn group_of(st: &State, g: &GroupRec) -> DocGroup {
    DocGroup {
        id: g.id.clone(),
        name: g.name.clone(),
        document_count: st.docs.iter().filter(|d| d.group_id == g.id).count() as i32,
        is_default: g.is_default,
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl GroupService {
    /// “未分组”排第一，其余按名称排序
    pub async fn list_groups(&self) -> CoreResult<Vec<DocGroup>> {
        let st = self.sh.lock();
        let mut v: Vec<DocGroup> = st.groups.iter().map(|g| group_of(&st, g)).collect();
        v.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.cmp(&b.name)));
        Ok(v)
    }

    pub async fn create_group(&self, name: String) -> CoreResult<DocGroup> {
        let Name(name) = Name::try_from(name)?;
        self.sh.with(|st| {
            if st.groups.iter().any(|g| g.name == name) {
                return Err(fail(ErrorCode::NameConflict, "分组重名"));
            }
            let id = st.new_id("group");
            st.groups.push(GroupRec {
                id: id.clone(),
                name,
                is_default: false,
            });
            st.dirty.insert(DataChange::Groups);
            let g = st.groups.last().expect("刚加入的分组必然存在");
            Ok(group_of(st, g))
        })
    }

    pub async fn rename_group(&self, id: String, name: String) -> CoreResult<DocGroup> {
        let Name(name) = Name::try_from(name)?;
        self.sh.with(|st| {
            let i = st
                .groups
                .iter()
                .position(|g| g.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "group"))?;
            if st.groups[i].is_default {
                return Err(fail(ErrorCode::NotAllowed, "“未分组”不能改名"));
            }
            if st.groups.iter().any(|g| g.name == name && g.id != id) {
                return Err(fail(ErrorCode::NameConflict, "分组重名"));
            }
            st.groups[i].name = name;
            st.dirty.insert(DataChange::Groups);
            Ok(group_of(st, &st.groups[i]))
        })
    }

    /// 其中的文档移到“未分组”
    pub async fn delete_group(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st
                .groups
                .iter()
                .position(|g| g.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "group"))?;
            if st.groups[i].is_default {
                return Err(fail(ErrorCode::NotAllowed, "“未分组”不能删除"));
            }
            st.groups.remove(i);
            for d in st.docs.iter_mut().filter(|d| d.group_id == id) {
                d.group_id = DEFAULT_GROUP_ID.into();
            }
            st.dirty.extend([DataChange::Groups, DataChange::Documents]);
            Ok(())
        })
    }
}
